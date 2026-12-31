//! Reads which C++ classes, functions and properties a saved Unreal asset uses,
//! straight from the `.uasset` or `.umap` file. Only the tables at the start of
//! the file and the few objects that can hold a usage are read, so large assets
//! cost no more memory than small ones.
//!
//! The layout follows `PackageFileSummary.cpp`, `ObjectResource.cpp` and
//! `PropertyTag.cpp` in the engine's CoreUObject module.

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const PACKAGE_TAG: u32 = 0x9E2A_83C1;
const PACKAGE_COOKED_WITHOUT_EDITOR_DATA: u32 = 0x8000_0000;
/// Older packages lack the 32-bit name hashes. Unreal 4.12 and later write this.
const OLDEST_UE4_VERSION: i32 = 504;
const NEWEST_LEGACY_VERSION: i32 = -9;
const NEWEST_UE5_VERSION: i32 = 1018;
/// Far above any real asset, to fail on a misread size instead of allocating it.
const MAX_READ: u64 = 512 * 1024 * 1024;

/// Every Blueprint refers to these because of how it is stored.
const BLUEPRINT_INTERNALS: &[&str] = &[
    "Blueprint",
    "BlueprintGeneratedClass",
    "ComponentDelegateBinding",
    "EdGraph",
    "PointerToUberGraphFrame",
    "SCS_Node",
    "SimpleConstructionScript",
];

mod ue4 {
    pub const SERIALIZE_TEXT_IN_PACKAGES: i32 = 459;
    pub const PRELOAD_DEPENDENCIES: i32 = 507;
    pub const TEMPLATE_INDEX: i32 = 508;
    pub const LARGE_EXPORT_SIZES: i32 = 511;
    pub const LOCALIZATION_ID: i32 = 516;
    pub const NON_OUTER_PACKAGE_IMPORT: i32 = 520;
}

mod ue5 {
    pub const OPTIONAL_RESOURCES: i32 = 1003;
    pub const REMOVE_EXPORT_GUID: i32 = 1005;
    pub const EXPORT_IS_INHERITED: i32 = 1006;
    pub const SOFT_OBJECT_PATH_LIST: i32 = 1008;
    pub const SCRIPT_SERIALIZATION_OFFSET: i32 = 1010;
    pub const PROPERTY_TAG_EXTENSION: i32 = 1011;
    pub const PROPERTY_TAG_COMPLETE_TYPE: i32 = 1012;
    pub const SAVED_HASH: i32 = 1016;
}

/// How a Blueprint uses a function or property.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MemberUse {
    Calls,
    /// An event node, or a Blueprint function that overrides a C++ one.
    Implements,
    Reads,
    Writes,
    /// Binds to, unbinds from or triggers an event dispatcher.
    Dispatcher,
    SetsDefault,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Member {
    pub usage: MemberUse,
    pub name: String,
    /// Path of the class the member is looked up in, without the `U` or `A`
    /// prefix, such as `/Script/Engine.Actor`. `None` is the Blueprint itself.
    pub owner: Option<String>,
    /// Path of the graph or object within the asset, such as `EventGraph`.
    pub location: String,
    /// The graph node, if the usage is in one.
    pub node: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedClass {
    /// Name within the asset, such as `BP_Door_C`.
    pub name: String,
    /// Path of the parent class.
    pub parent: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    pub classes: Vec<GeneratedClass>,
    /// Paths of the C++ classes, structs and enums the asset refers to.
    pub types: Vec<String>,
    pub members: Vec<Member>,
}

impl Asset {
    pub fn is_empty(&self) -> bool {
        self.classes.is_empty() && self.types.is_empty() && self.members.is_empty()
    }
}

/// `project_modules` limits what is kept of assets that are not Blueprints:
/// every texture and material refers to engine classes.
pub fn read(path: &Path, project_modules: &HashSet<String>) -> Result<Asset> {
    let mut file = File::open(path)?;
    let Some(package) = Package::read(&mut file)? else {
        return Ok(Asset::default());
    };
    package.usages(&mut file, project_modules)
}

struct Import {
    class_name: String,
    outer: i32,
    name: String,
}

struct Export {
    class: i32,
    parent: i32,
    outer: i32,
    name: String,
    /// Where the object's properties are in the file.
    offset: u64,
    size: u64,
}

struct Package {
    names: Vec<String>,
    imports: Vec<Import>,
    exports: Vec<Export>,
    ue5_version: i32,
}

struct Summary {
    header_size: u64,
    ue4_version: i32,
    ue5_version: i32,
    cooked: bool,
    names: (i32, i32),
    exports: (i32, i32),
    imports: (i32, i32),
}

impl Summary {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(bytes);
        ensure!(reader.u32()? == PACKAGE_TAG, "not an Unreal asset");
        // Newer versions add bits above the version number.
        let legacy_version = reader.i32()?;
        ensure!(
            (NEWEST_LEGACY_VERSION..=-5).contains(&legacy_version),
            "unsupported asset format {legacy_version}"
        );
        reader.i32()?;
        let ue4_version = reader.i32()?;
        let ue5_version = if legacy_version <= -8 {
            reader.i32()?
        } else {
            0
        };
        reader.i32()?;
        ensure!(
            ue4_version != 0 || ue5_version != 0,
            "saved without version numbers"
        );
        ensure!(
            ue4_version >= OLDEST_UE4_VERSION,
            "saved by an Unreal Engine before 4.12; resave it to include it"
        );
        ensure!(
            ue5_version <= NEWEST_UE5_VERSION,
            "saved by a newer Unreal Engine than wu-unreal supports (version {ue5_version})"
        );
        let mut header_size = 0;
        if ue5_version >= ue5::SAVED_HASH {
            reader.skip(20)?;
            header_size = reader.i32()?;
        }
        let custom_versions = reader.count()?;
        reader.skip(custom_versions * 20)?;
        if ue5_version < ue5::SAVED_HASH {
            header_size = reader.i32()?;
        }
        reader.string()?;
        let cooked = reader.u32()? & PACKAGE_COOKED_WITHOUT_EDITOR_DATA != 0;
        let names = (reader.i32()?, reader.i32()?);
        if ue5_version >= ue5::SOFT_OBJECT_PATH_LIST {
            reader.skip(8)?;
        }
        if !cooked && ue4_version >= ue4::LOCALIZATION_ID {
            reader.string()?;
        }
        if ue4_version >= ue4::SERIALIZE_TEXT_IN_PACKAGES {
            reader.skip(8)?;
        }
        let exports = (reader.i32()?, reader.i32()?);
        let imports = (reader.i32()?, reader.i32()?);
        Ok(Self {
            header_size: u64::try_from(header_size).context("negative header size")?,
            ue4_version,
            ue5_version,
            cooked,
            names,
            exports,
            imports,
        })
    }
}

impl Package {
    /// `None` for cooked packages, which no longer hold Blueprint graphs.
    fn read(file: &mut File) -> Result<Option<Self>> {
        const FIRST_READ: u64 = 16 * 1024;
        let mut header = Vec::new();
        file.by_ref().take(FIRST_READ).read_to_end(&mut header)?;
        let summary = Summary::parse(&header)?;
        if summary.cooked {
            return Ok(None);
        }
        ensure!(summary.header_size <= MAX_READ, "header is too large");
        if let Some(missing) = summary.header_size.checked_sub(header.len() as u64) {
            file.by_ref().take(missing).read_to_end(&mut header)?;
        }

        let names = read_table(&header, summary.names, |reader| {
            let name = reader.string()?;
            reader.skip(4)?;
            Ok(name)
        })
        .context("reading names")?;
        let imports = read_table(&header, summary.imports, |reader| {
            reader.skip(8)?;
            let class_name = reader.name(&names)?;
            let outer = reader.i32()?;
            let name = reader.name(&names)?;
            if summary.ue4_version >= ue4::NON_OUTER_PACKAGE_IMPORT {
                reader.skip(8)?;
            }
            if summary.ue5_version >= ue5::OPTIONAL_RESOURCES {
                reader.skip(4)?;
            }
            Ok(Import {
                class_name,
                outer,
                name,
            })
        })
        .context("reading imports")?;
        let exports = read_table(&header, summary.exports, |reader| {
            read_export(reader, &names, &summary)
        })
        .context("reading exports")?;
        Ok(Some(Self {
            names,
            imports,
            exports,
            ue5_version: summary.ue5_version,
        }))
    }

    /// Path of an import (negative) or export (positive).
    fn object_path(&self, index: i32) -> Option<String> {
        let mut parts = Vec::new();
        let mut index = index;
        while index != 0 {
            // A damaged file could make the outers a loop.
            if parts.len() > 64 {
                return None;
            }
            let (name, outer) = if index < 0 {
                let import = self.imports.get(usize::try_from(-(index + 1)).ok()?)?;
                (&import.name, import.outer)
            } else {
                let export = self.exports.get(usize::try_from(index - 1).ok()?)?;
                (&export.name, export.outer)
            };
            parts.push(name.as_str());
            index = outer;
        }
        parts.reverse();
        (!parts.is_empty()).then(|| parts.join("."))
    }

    fn usages(&self, file: &mut File, project_modules: &HashSet<String>) -> Result<Asset> {
        let in_project =
            |path: &str| script_module(path).is_some_and(|module| project_modules.contains(module));
        let mut classes = Vec::new();
        for export in &self.exports {
            let class = self.object_path(export.class).unwrap_or_default();
            if export.name.ends_with("_C")
                && short_name(&class).ends_with("GeneratedClass")
                && let Some(parent) = self.object_path(export.parent)
            {
                classes.push(GeneratedClass {
                    name: export.name.clone(),
                    parent,
                });
            }
        }

        let mut types = BTreeSet::new();
        for (index, import) in self.imports.iter().enumerate() {
            if !matches!(
                import.class_name.as_str(),
                "Class" | "ScriptStruct" | "Enum"
            ) {
                continue;
            }
            let index = i32::try_from(index).context("too many imports")?;
            if let Some(path) = self.object_path(-index - 1)
                && path.starts_with("/Script/")
                && (!classes.is_empty() || in_project(&path))
                && !path.starts_with("/Script/BlueprintGraph.")
                && !path.starts_with("/Script/CoreUObject.")
                && !BLUEPRINT_INTERNALS.contains(&short_name(&path))
            {
                types.insert(path);
            }
        }

        let mut members = Vec::new();
        for (index, export) in self.exports.iter().enumerate() {
            let Some(class) = self.object_path(export.class) else {
                continue;
            };
            let is_node = short_name(&class).starts_with("K2Node");
            let has_defaults =
                (!class.starts_with("/Script/") || in_project(&class)) && self.is_default(export);
            if !is_node && !has_defaults || export.size == 0 {
                continue;
            }
            ensure!(export.size <= MAX_READ, "{} is too large", export.name);
            let size = usize::try_from(export.size)?;
            let mut bytes = Vec::with_capacity(size);
            file.seek(SeekFrom::Start(export.offset))?;
            file.by_ref().take(export.size).read_to_end(&mut bytes)?;
            ensure!(bytes.len() == size, "the file is cut short");
            if is_node {
                self.read_node(export, short_name(&class), &bytes, &mut members)
            } else {
                self.read_defaults(index, export, &class, &bytes, &mut members)
            }
            .with_context(|| format!("reading {}", export.name))?;
        }
        members.sort();
        members.dedup();
        Ok(Asset {
            classes,
            types: types.into_iter().collect(),
            members,
        })
    }

    /// Whether the object holds default values: those of a class or one of its
    /// components, or an asset of its own such as a data asset.
    fn is_default(&self, export: &Export) -> bool {
        if export.outer == 0 || export.name.ends_with("_GEN_VARIABLE") {
            return true;
        }
        export.name.starts_with("Default__")
            || self.object_path(export.outer).is_some_and(|path| {
                path.split('.')
                    .any(|part| part.starts_with("Default__") || part.ends_with("_GEN_VARIABLE"))
            })
    }

    /// Path within the asset: `Asset.EventGraph` is `EventGraph`.
    fn location(&self, index: i32) -> String {
        let path = self.object_path(index).unwrap_or_default();
        match path.split_once('.') {
            Some((_, location)) => location.to_string(),
            None => path,
        }
    }

    fn read_node(
        &self,
        export: &Export,
        node_class: &str,
        bytes: &[u8],
        members: &mut Vec<Member>,
    ) -> Result<()> {
        let mut push = |usage, name: String, owner| {
            members.push(Member {
                usage,
                name,
                owner,
                location: self.location(export.outer),
                node: Some(export.name.clone()),
            });
        };
        let mut delegate = (None, None);
        let mut factory = (None, None);
        for property in self.object_properties(bytes)? {
            let mut value = Reader::new(property.value);
            match property.name.as_str() {
                "DelegatePropertyName" => delegate.0 = Some(value.name(&self.names)?),
                "DelegateOwnerClass" => delegate.1 = self.object_path(value.i32()?),
                "ProxyFactoryFunctionName" => factory.0 = Some(value.name(&self.names)?),
                "ProxyFactoryClass" => factory.1 = self.object_path(value.i32()?),
                name if property.struct_name.as_deref() == Some("MemberReference") => {
                    let usage = match name {
                        "FunctionReference" if node_class == "K2Node_FunctionEntry" => {
                            MemberUse::Implements
                        }
                        // It names the same function as the entry node.
                        "FunctionReference" if node_class == "K2Node_FunctionResult" => continue,
                        "FunctionReference" => MemberUse::Calls,
                        "EventReference" => MemberUse::Implements,
                        "DelegateReference" => MemberUse::Dispatcher,
                        "VariableReference" if node_class == "K2Node_VariableSet" => {
                            MemberUse::Writes
                        }
                        _ => MemberUse::Reads,
                    };
                    let mut owner = None;
                    let mut member = None;
                    for field in self.properties(&mut value)? {
                        let mut value = Reader::new(field.value);
                        match field.name.as_str() {
                            "MemberParent" => owner = self.object_path(value.i32()?),
                            "MemberName" => member = Some(value.name(&self.names)?),
                            _ => {}
                        }
                    }
                    // The parent of a delegate signature is a package, not a class.
                    if let Some(member) = member
                        && !member.ends_with("__DelegateSignature")
                    {
                        push(usage, member, owner);
                    }
                }
                _ => {}
            }
        }
        if let (Some(name), Some(owner)) = delegate {
            push(MemberUse::Dispatcher, name, Some(owner));
        }
        if let (Some(name), Some(owner)) = factory {
            push(MemberUse::Calls, name, Some(owner));
        }
        Ok(())
    }

    fn read_defaults(
        &self,
        index: usize,
        export: &Export,
        class: &str,
        bytes: &[u8],
        members: &mut Vec<Member>,
    ) -> Result<()> {
        let own_index = i32::try_from(index + 1)?;
        let is_own_class = self
            .exports
            .get(usize::try_from(export.class - 1).unwrap_or(usize::MAX))
            .is_some();
        for property in self.object_properties(bytes)? {
            // A pointer to a component of its own differs from the parent's in
            // every Blueprint, without anyone having changed it.
            let is_own_component = property.kind == "ObjectProperty"
                && usize::try_from(Reader::new(property.value).i32()? - 1)
                    .ok()
                    .and_then(|index| self.exports.get(index))
                    .is_some_and(|object| object.outer == own_index);
            let is_internal = property
                .struct_name
                .as_deref()
                .is_some_and(|name| BLUEPRINT_INTERNALS.contains(&name));
            if is_own_component || is_internal {
                continue;
            }
            members.push(Member {
                usage: MemberUse::SetsDefault,
                name: property.name,
                owner: (!is_own_class).then(|| class.to_string()),
                location: export.name.clone(),
                node: None,
            });
        }
        Ok(())
    }

    fn object_properties<'a>(&self, bytes: &'a [u8]) -> Result<Vec<Property<'a>>> {
        let mut reader = Reader::new(bytes);
        if self.ue5_version >= ue5::PROPERTY_TAG_EXTENSION && reader.u8()? & 0x02 != 0 {
            reader.skip(1)?;
        }
        self.properties(&mut reader)
    }

    fn properties<'a>(&self, reader: &mut Reader<'a>) -> Result<Vec<Property<'a>>> {
        let mut properties = Vec::new();
        while !reader.is_at_end() {
            let name = reader.name(&self.names)?;
            if name == "None" {
                break;
            }
            let (kind, struct_name, size) = if self.ue5_version >= ue5::PROPERTY_TAG_COMPLETE_TYPE {
                self.read_tag(reader)?
            } else {
                self.read_older_tag(reader)?
            };
            properties.push(Property {
                name,
                kind,
                struct_name,
                value: reader.bytes(size)?,
            });
        }
        Ok(properties)
    }

    fn read_tag(&self, reader: &mut Reader) -> Result<(String, Option<String>, usize)> {
        let mut struct_name = None;
        let mut kind = String::new();
        // The type is a tree, written depth first.
        let mut remaining = 1;
        let mut position = 0;
        while remaining > 0 {
            let name = reader.name(&self.names)?;
            let children = reader.count()?;
            remaining += children;
            remaining -= 1;
            match position {
                0 => kind = name,
                1 if kind == "StructProperty" => struct_name = Some(name),
                _ => {}
            }
            position += 1;
        }
        let size = reader.count()?;
        let flags = reader.u8()?;
        if flags & 0x01 != 0 {
            reader.skip(4)?;
        }
        if flags & 0x02 != 0 {
            reader.skip(16)?;
        }
        if flags & 0x04 != 0 {
            read_tag_extensions(reader)?;
        }
        Ok((kind, struct_name, size))
    }

    fn read_older_tag(&self, reader: &mut Reader) -> Result<(String, Option<String>, usize)> {
        let kind = reader.name(&self.names)?;
        let size = reader.count()?;
        reader.skip(4)?;
        let mut struct_name = None;
        match kind.as_str() {
            "StructProperty" => {
                struct_name = Some(reader.name(&self.names)?);
                reader.skip(16)?;
            }
            "BoolProperty" => reader.skip(1)?,
            "ByteProperty" | "EnumProperty" | "ArrayProperty" | "OptionalProperty" => {
                reader.skip(8)?
            }
            "SetProperty" => reader.skip(8)?,
            "MapProperty" => reader.skip(16)?,
            _ => {}
        }
        if reader.u8()? != 0 {
            reader.skip(16)?;
        }
        if self.ue5_version >= ue5::PROPERTY_TAG_EXTENSION {
            read_tag_extensions(reader)?;
        }
        Ok((kind, struct_name, size))
    }
}

struct Property<'a> {
    name: String,
    kind: String,
    struct_name: Option<String>,
    value: &'a [u8],
}

fn read_tag_extensions(reader: &mut Reader) -> Result<()> {
    let extensions = reader.u8()?;
    if extensions & 0x02 != 0 {
        // An operation byte and a 32-bit bool.
        reader.skip(5)?;
    }
    if extensions & 0x04 != 0 {
        reader.skip(4)?;
    }
    Ok(())
}

fn read_table<T>(
    header: &[u8],
    (count, offset): (i32, i32),
    mut read: impl FnMut(&mut Reader) -> Result<T>,
) -> Result<Vec<T>> {
    let mut reader = Reader::new(header);
    reader.skip(usize::try_from(offset)?)?;
    (0..count).map(|_| read(&mut reader)).collect()
}

fn read_export(reader: &mut Reader, names: &[String], summary: &Summary) -> Result<Export> {
    let class = reader.i32()?;
    let parent = reader.i32()?;
    if summary.ue4_version >= ue4::TEMPLATE_INDEX {
        reader.skip(4)?;
    }
    let outer = reader.i32()?;
    let name = reader.name(names)?;
    reader.skip(4)?;
    let (size, offset) = if summary.ue4_version >= ue4::LARGE_EXPORT_SIZES {
        (reader.u64()?, reader.u64()?)
    } else {
        (u64::try_from(reader.i32()?)?, u64::try_from(reader.i32()?)?)
    };
    // Forced export, not for client, not for server.
    reader.skip(12)?;
    if summary.ue5_version < ue5::REMOVE_EXPORT_GUID {
        reader.skip(16)?;
    }
    if summary.ue5_version >= ue5::EXPORT_IS_INHERITED {
        reader.skip(4)?;
    }
    // Package flags, not always loaded for editor game, is asset.
    reader.skip(12)?;
    if summary.ue5_version >= ue5::OPTIONAL_RESOURCES {
        reader.skip(4)?;
    }
    if summary.ue4_version >= ue4::PRELOAD_DEPENDENCIES {
        reader.skip(20)?;
    }
    let (start, end) = if summary.ue5_version >= ue5::SCRIPT_SERIALIZATION_OFFSET {
        (reader.u64()?, reader.u64()?)
    } else {
        (0, size)
    };
    ensure!(start <= end && end <= size, "bad property range in {name}");
    Ok(Export {
        class,
        parent,
        outer,
        name,
        offset: offset.checked_add(start).context("bad object offset")?,
        size: end - start,
    })
}

/// `Actor` for `/Script/Engine.Actor`.
pub fn short_name(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

/// `Engine` for `/Script/Engine.Actor`.
pub fn script_module(path: &str) -> Option<&str> {
    path.strip_prefix("/Script/")?.split('.').next()
}

struct Reader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_at_end(&self) -> bool {
        self.position >= self.bytes.len()
    }

    fn bytes(&mut self, count: usize) -> Result<&'a [u8]> {
        let bytes = self
            .position
            .checked_add(count)
            .and_then(|end| self.bytes.get(self.position..end))
            .context("unexpected end of data")?;
        self.position += count;
        Ok(bytes)
    }

    fn skip(&mut self, count: usize) -> Result<()> {
        self.bytes(count).map(|_| ())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.bytes(N)?.try_into()?)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn count(&mut self) -> Result<usize> {
        usize::try_from(self.i32()?).context("negative count")
    }

    /// Length-prefixed and zero-terminated. A negative length means UTF-16.
    fn string(&mut self) -> Result<String> {
        let length = self.i32()?;
        if length >= 0 {
            let bytes = self.bytes(usize::try_from(length)?)?;
            let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
            // Not UTF-8: Unreal widens each byte.
            return Ok(bytes.iter().map(|byte| char::from(*byte)).collect());
        }
        let Some(length) = length.checked_neg() else {
            bail!("bad string length");
        };
        let bytes = self.bytes(usize::try_from(length)?.saturating_mul(2))?;
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let units = units.strip_suffix(&[0]).unwrap_or(&units);
        Ok(String::from_utf16_lossy(units))
    }

    /// An index into the name table, and a number that stands for a `_N` suffix.
    fn name(&mut self, names: &[String]) -> Result<String> {
        let index = self.count()?;
        let number = self.i32()?;
        let name = names.get(index).context("name out of range")?;
        Ok(if number > 0 {
            format!("{name}_{}", number - 1)
        } else {
            name.clone()
        })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Writes a package the way Unreal does, since the engine's own assets
    /// cannot be redistributed with Wu.
    pub struct PackageBuilder {
        ue5_version: i32,
        names: Vec<String>,
        imports: Vec<(String, i32, String)>,
        exports: Vec<(i32, i32, i32, String, Vec<u8>)>,
    }

    impl PackageBuilder {
        pub fn new(ue5_version: i32) -> Self {
            Self {
                ue5_version,
                names: vec!["None".into()],
                imports: Vec::new(),
                exports: Vec::new(),
            }
        }

        fn name(&mut self, name: &str) -> Vec<u8> {
            let index = self
                .names
                .iter()
                .position(|existing| existing == name)
                .unwrap_or_else(|| {
                    self.names.push(name.into());
                    self.names.len() - 1
                });
            let mut bytes = (index as i32).to_le_bytes().to_vec();
            bytes.extend(0i32.to_le_bytes());
            bytes
        }

        pub fn import(&mut self, class_name: &str, outer: i32, name: &str) -> i32 {
            self.imports.push((class_name.into(), outer, name.into()));
            -(self.imports.len() as i32)
        }

        pub fn class(&mut self, module: &str, name: &str) -> i32 {
            let package = self.import("Package", 0, &format!("/Script/{module}"));
            self.import("Class", package, name)
        }

        pub fn export(
            &mut self,
            class: i32,
            parent: i32,
            outer: i32,
            name: &str,
            properties: Vec<u8>,
        ) -> i32 {
            let mut bytes = Vec::new();
            if self.ue5_version >= ue5::PROPERTY_TAG_EXTENSION {
                bytes.push(0);
            }
            bytes.extend(properties);
            bytes.extend(self.name("None"));
            self.exports
                .push((class, parent, outer, name.into(), bytes));
            self.exports.len() as i32
        }

        pub fn property(&mut self, name: &str, types: &[&str], value: &[u8]) -> Vec<u8> {
            let mut bytes = self.name(name);
            if self.ue5_version >= ue5::PROPERTY_TAG_COMPLETE_TYPE {
                for (index, kind) in types.iter().enumerate() {
                    bytes.extend(self.name(kind));
                    let children = i32::from(index + 1 < types.len());
                    bytes.extend(children.to_le_bytes());
                }
                bytes.extend((value.len() as i32).to_le_bytes());
                bytes.push(0);
            } else {
                bytes.extend(self.name(types[0]));
                bytes.extend((value.len() as i32).to_le_bytes());
                bytes.extend(0i32.to_le_bytes());
                if let Some(inner) = types.get(1) {
                    bytes.extend(self.name(inner));
                    bytes.extend([0; 16]);
                }
                bytes.push(0);
            }
            bytes.extend(value);
            bytes
        }

        pub fn member_reference(&mut self, tag: &str, owner: Option<i32>, member: &str) -> Vec<u8> {
            let mut value = Vec::new();
            if let Some(owner) = owner {
                value.extend(self.property(
                    "MemberParent",
                    &["ObjectProperty"],
                    &owner.to_le_bytes(),
                ));
            }
            let name = self.name(member);
            value.extend(self.property("MemberName", &["NameProperty"], &name));
            value.extend(self.name("None"));
            self.property(tag, &["StructProperty", "MemberReference"], &value)
        }

        pub fn build(mut self) -> Vec<u8> {
            let modern = self.ue5_version >= ue5::SAVED_HASH;
            let imports = std::mem::take(&mut self.imports);
            let exports = std::mem::take(&mut self.exports);
            let mut import_table = Vec::new();
            for (class_name, outer, name) in &imports {
                import_table.extend(self.name("/Script/CoreUObject"));
                import_table.extend(self.name(class_name));
                import_table.extend(outer.to_le_bytes());
                import_table.extend(self.name(name));
                import_table.extend(self.name("None"));
                if self.ue5_version >= ue5::OPTIONAL_RESOURCES {
                    import_table.extend([0; 4]);
                }
            }
            let export_names: Vec<Vec<u8>> =
                exports.iter().map(|export| self.name(&export.3)).collect();
            let export_table = |mut offset: u64| {
                let mut table: Vec<u8> = Vec::new();
                for (export, name) in exports.iter().zip(&export_names) {
                    let size = export.4.len() as u64;
                    for index in [export.0, export.1, 0, export.2] {
                        table.extend(index.to_le_bytes());
                    }
                    table.extend(name);
                    table.extend([0; 4]);
                    table.extend(size.to_le_bytes());
                    table.extend(offset.to_le_bytes());
                    table.extend([0; 12]);
                    if self.ue5_version < ue5::REMOVE_EXPORT_GUID {
                        table.extend([0; 16]);
                    }
                    if self.ue5_version >= ue5::EXPORT_IS_INHERITED {
                        table.extend([0; 4]);
                    }
                    table.extend([0; 12]);
                    if self.ue5_version >= ue5::OPTIONAL_RESOURCES {
                        table.extend([0; 4]);
                    }
                    table.extend([0; 20]);
                    if self.ue5_version >= ue5::SCRIPT_SERIALIZATION_OFFSET {
                        table.extend(0u64.to_le_bytes());
                        table.extend(size.to_le_bytes());
                    }
                    offset += size;
                }
                table
            };
            let mut name_table = Vec::new();
            for name in &self.names {
                name_table.extend(string(name));
                name_table.extend([0; 4]);
            }
            let summary = |header_size: usize, offsets: [usize; 3]| {
                let mut bytes = PACKAGE_TAG.to_le_bytes().to_vec();
                let legacy: i32 = if modern { -9 } else { -8 };
                for value in [legacy, 864, 522, self.ue5_version, 0] {
                    bytes.extend(value.to_le_bytes());
                }
                let header_size = (header_size as i32).to_le_bytes();
                if modern {
                    bytes.extend([0; 20]);
                    bytes.extend(header_size);
                }
                bytes.extend(1i32.to_le_bytes());
                bytes.extend([7; 20]);
                if !modern {
                    bytes.extend(header_size);
                }
                bytes.extend(string("/Game/Test"));
                bytes.extend(0u32.to_le_bytes());
                bytes.extend((self.names.len() as i32).to_le_bytes());
                bytes.extend((offsets[0] as i32).to_le_bytes());
                if self.ue5_version >= ue5::SOFT_OBJECT_PATH_LIST {
                    bytes.extend([0; 8]);
                }
                bytes.extend(string("LocalizationId"));
                bytes.extend([0; 8]);
                bytes.extend((exports.len() as i32).to_le_bytes());
                bytes.extend((offsets[1] as i32).to_le_bytes());
                bytes.extend((imports.len() as i32).to_le_bytes());
                bytes.extend((offsets[2] as i32).to_le_bytes());
                bytes
            };
            let names_at = summary(0, [0; 3]).len();
            let imports_at = names_at + name_table.len();
            let exports_at = imports_at + import_table.len();
            let header_size = exports_at + export_table(0).len();
            let mut bytes = summary(header_size, [names_at, exports_at, imports_at]);
            bytes.extend(name_table);
            bytes.extend(import_table);
            bytes.extend(export_table(header_size as u64));
            for export in &exports {
                bytes.extend(&export.4);
            }
            bytes
        }
    }

    fn string(text: &str) -> Vec<u8> {
        let mut bytes = (text.len() as i32 + 1).to_le_bytes().to_vec();
        bytes.extend(text.as_bytes());
        bytes.push(0);
        bytes
    }

    /// A Blueprint child of `parent` whose event graph calls `function` on itself
    /// and which changes the default of `property`.
    pub fn blueprint(
        ue5_version: i32,
        name: &str,
        parent: (&str, &str),
        function: &str,
        property: &str,
    ) -> Vec<u8> {
        let mut package = PackageBuilder::new(ue5_version);
        let blueprint_class = package.class("Engine", "Blueprint");
        let generated = package.class("Engine", "BlueprintGeneratedClass");
        let graph_class = package.class("Engine", "EdGraph");
        let call_class = package.class("BlueprintGraph", "K2Node_CallFunction");
        let parent = if parent.0.starts_with('/') {
            let outer = package.import("Package", 0, parent.0);
            package.import("BlueprintGeneratedClass", outer, parent.1)
        } else {
            package.class(parent.0, parent.1)
        };
        let blueprint = package.export(blueprint_class, 0, 0, name, Vec::new());
        let class = package.export(generated, parent, 0, &format!("{name}_C"), Vec::new());
        let graph = package.export(graph_class, 0, blueprint, "EventGraph", Vec::new());
        let reference = package.member_reference("FunctionReference", None, function);
        package.export(call_class, 0, graph, "K2Node_CallFunction_0", reference);
        let default = package.property(property, &["FloatProperty"], &1f32.to_le_bytes());
        let component = package.class("Engine", "SceneComponent");
        let root_index = package.exports.len() as i32 + 1;
        let root = package.property("Root", &["ObjectProperty"], &root_index.to_le_bytes());
        package.export(component, 0, root_index + 1, "RootComponent", Vec::new());
        let default = [default, root].concat();
        package.export(class, 0, 0, &format!("Default__{name}_C"), default);
        package.build()
    }

    fn parse(bytes: &[u8], modules: &[&str]) -> Result<Asset> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Test.uasset");
        std::fs::write(&path, bytes)?;
        read(
            &path,
            &modules.iter().map(|module| module.to_string()).collect(),
        )
    }

    #[test]
    fn reads_old_and_new_formats() {
        // UE 4.27, 5.0, 5.3, 5.5 and 5.9.
        for version in [0, 1004, 1009, 1012, 1018] {
            let bytes = blueprint(version, "BP_Door", ("Game", "Door"), "Open", "Speed");
            let asset = parse(&bytes, &["Game"]).unwrap();
            assert_eq!(
                asset.classes,
                [GeneratedClass {
                    name: "BP_Door_C".into(),
                    parent: "/Script/Game.Door".into()
                }],
                "version {version}"
            );
            assert!(asset.types.contains(&"/Script/Game.Door".to_string()));
            assert_eq!(
                asset.members,
                [
                    Member {
                        usage: MemberUse::Calls,
                        name: "Open".into(),
                        owner: None,
                        location: "EventGraph".into(),
                        node: Some("K2Node_CallFunction_0".into()),
                    },
                    Member {
                        usage: MemberUse::SetsDefault,
                        name: "Speed".into(),
                        owner: None,
                        location: "Default__BP_Door_C".into(),
                        node: None,
                    },
                ],
                "version {version}"
            );
        }
    }

    #[test]
    fn reads_owners_dispatchers_and_async_nodes() {
        let mut package = PackageBuilder::new(1018);
        let door = package.class("Game", "Door");
        let set = package.class("BlueprintGraph", "K2Node_VariableSet");
        let bound = package.class("BlueprintGraph", "K2Node_ComponentBoundEvent");
        let event = package.class("BlueprintGraph", "K2Node_Event");
        let asynchronous = package.class("BlueprintGraph", "K2Node_AsyncAction");
        let reference = package.member_reference("VariableReference", Some(door), "Speed");
        package.export(set, 0, 0, "Set", reference);
        let mut properties =
            package.member_reference("EventReference", Some(door), "X__DelegateSignature");
        let name = package.name("OnOpened");
        properties.extend(package.property("DelegatePropertyName", &["NameProperty"], &name));
        properties.extend(package.property(
            "DelegateOwnerClass",
            &["ObjectProperty"],
            &door.to_le_bytes(),
        ));
        package.export(bound, 0, 0, "Bound", properties);
        let reference = package.member_reference("EventReference", Some(door), "OnOpen");
        package.export(event, 0, 0, "Event", reference);
        let name = package.name("OpenLater");
        let mut properties = package.property("ProxyFactoryFunctionName", &["NameProperty"], &name);
        properties.extend(package.property(
            "ProxyFactoryClass",
            &["ObjectProperty"],
            &door.to_le_bytes(),
        ));
        package.export(asynchronous, 0, 0, "Async", properties);

        let asset = parse(&package.build(), &[]).unwrap();
        let members: Vec<(MemberUse, &str)> = asset
            .members
            .iter()
            .map(|member| (member.usage, member.name.as_str()))
            .collect();
        assert_eq!(
            members,
            [
                (MemberUse::Calls, "OpenLater"),
                (MemberUse::Implements, "OnOpen"),
                (MemberUse::Writes, "Speed"),
                (MemberUse::Dispatcher, "OnOpened"),
            ]
        );
        assert!(
            asset
                .members
                .iter()
                .all(|member| member.owner.as_deref() == Some("/Script/Game.Door"))
        );
    }

    #[test]
    fn keeps_only_project_types_of_other_assets() {
        let mut package = PackageBuilder::new(1018);
        let item = package.class("Game", "ItemData");
        package.class("Engine", "Texture2D");
        let value = package.property("Price", &["IntProperty"], &5i32.to_le_bytes());
        package.export(item, 0, 0, "DA_Sword", value);
        let bytes = package.build();

        let asset = parse(&bytes, &["Game"]).unwrap();
        assert_eq!(asset.types, ["/Script/Game.ItemData"]);
        assert_eq!(asset.members[0].name, "Price");
        assert_eq!(
            asset.members[0].owner.as_deref(),
            Some("/Script/Game.ItemData")
        );
        assert!(parse(&bytes, &["Other"]).unwrap().is_empty());
    }

    #[test]
    fn reports_damaged_and_unknown_files() {
        assert!(parse(b"not an asset at all", &[]).is_err());
        let bytes = blueprint(1018, "BP_Door", ("Game", "Door"), "Open", "Speed");
        for length in 0..bytes.len() {
            assert!(
                parse(&bytes[..length], &["Game"]).is_err(),
                "cut at {length}"
            );
        }
        let newer = blueprint(1019, "BP_Door", ("Game", "Door"), "Open", "Speed");
        let error = parse(&newer, &[]).unwrap_err().to_string();
        assert!(error.contains("newer Unreal Engine"), "{error}");
    }
}
