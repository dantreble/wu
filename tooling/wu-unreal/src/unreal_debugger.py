"""Written by wu-unreal: LLDB support for Unreal projects on Windows.

`unreal_project_symbols` loads debug symbols for the project's modules only.
LLDB otherwise reads the PDB of every engine module, which takes many gigabytes.
`unreal_engine_symbols Engine` adds the symbols of one engine module, to step into it.

The formatters show strings, names, containers, objects and maths types by reading
memory: evaluating C++ expressions, as Epic's formatters do, is unreliable with PDBs.
"""

import glob
import json
import mmap
import os
import shlex
import shutil
import struct

import lldb

MAX_CHARACTERS = 2048
MAX_ELEMENTS = 10000
SYMBOLS_FOLDER = os.path.join(".wu", "debugger", "symbols")
ENGINE_MODULES_FILE = os.path.join(".wu", "debugger", "engine-modules.txt")
SYMBOL_READERS = ("native-pdb", "pdb")

# Step Into skips these, or it stops in their inlined members first, where the
# engine function's locals are hidden. `^std::` is LLDB's own default.
STEP_OVER = "^(std::|(TObjectPtr|TArray|TSharedPtr|TSharedRef|TWeakObjectPtr|TUniquePtr)<)"


# Symbols

# The folders and manifest of the project being debugged, for later commands.
session = {}


def manifest_modules(manifest):
    """The DLLs listed in a build manifest, by module name."""
    try:
        with open(manifest, encoding="utf-8-sig") as file:
            names = json.load(file).get("Modules", {})
    except (OSError, ValueError) as error:
        print("Skipped %s: %s" % (manifest, error))
        return {}
    folder = os.path.dirname(manifest)
    paths = {name: os.path.join(folder, dll) for name, dll in names.items()}
    return {name: path for name, path in paths.items() if os.path.isfile(path)}


def project_modules(project_folder, manifest_name):
    """The DLLs listed in the build manifests of the project and its plugins."""
    binaries = os.path.join("Binaries", "Win64", manifest_name)
    folder = glob.escape(project_folder)
    manifests = glob.glob(os.path.join(folder, binaries))
    manifests += glob.glob(os.path.join(folder, "Plugins", "**", binaries), recursive=True)
    return [path for manifest in manifests for path in manifest_modules(manifest).values()]


def engine_plugin_manifests(engine_folder, manifest_name):
    # Skips content and source, which hold most of the engine's plugin files.
    for folder, subfolders, _ in os.walk(os.path.join(engine_folder, "Plugins")):
        if "Binaries" in subfolders:
            manifest = os.path.join(folder, "Binaries", "Win64", manifest_name)
            if os.path.isfile(manifest):
                yield manifest
        skipped = ("Binaries", "Content", "Intermediate", "Resources", "Shaders", "Source")
        subfolders[:] = [name for name in subfolders if name not in skipped]


def engine_modules(engine_folder, manifest_name, names):
    """The DLLs of the engine modules called `names`, by lower-case name."""
    wanted = {name.lower() for name in names}
    found = {}

    def search(manifest):
        for name, path in manifest_modules(manifest).items():
            if name.lower() in wanted:
                found.setdefault(name.lower(), path)

    search(os.path.join(engine_folder, "Binaries", "Win64", manifest_name))
    if len(found) < len(wanted):
        for manifest in engine_plugin_manifests(engine_folder, manifest_name):
            search(manifest)
            if len(found) == len(wanted):
                break
    return found


def chosen_engine_modules(project_folder):
    """The engine modules to load symbols for in every session: one name per line."""
    try:
        with open(os.path.join(project_folder, ENGINE_MODULES_FILE), encoding="utf-8-sig") as file:
            lines = [line.partition("#")[0].strip() for line in file]
    except FileNotFoundError:
        return []
    return [line for line in lines if line]


# Correcting optimized variables
#
# MSVC describes optimized code in ways LLDB's PDB reader gets wrong. The project's
# symbols are loaded from a corrected copy, so other debuggers and the linker keep
# the original.

SCOPE_STARTS = {0x1102, 0x1103, 0x110F, 0x1110, 0x1132, 0x1146, 0x1147, 0x114D, 0x115D}
SCOPE_ENDS = {0x0006, 0x114E, 0x114F}
S_SKIP = 0x0007
S_LOCAL = 0x113E
S_REGREL32 = 0x1111
S_DEFRANGE_REGISTER = 0x1141
S_DEFRANGE_SUBFIELD_REGISTER = 0x1143
NO_STREAM = 0xFFFF


def whole_register(register):
    """The XMM register whose low part is `register`; LLDB only knows whole ones."""
    if 162 <= register <= 193 and (register - 162) % 4 == 0:
        return 154 + (register - 162) // 4
    if 194 <= register <= 201:
        return register - 194 + 154
    if 260 <= register <= 291 and (register - 260) % 4 == 0:
        return 252 + (register - 260) // 4
    if 292 <= register <= 299:
        return register - 292 + 252
    return None


def corrections(symbols, size):
    """Yields (offset, 16-bit value) for a module's symbol records."""
    scopes = [set()]
    offset = 4
    while offset + 4 <= size:
        length, kind = struct.unpack_from("<HH", symbols, offset)
        if length < 2:
            return
        body = offset + 4
        if kind in SCOPE_STARTS:
            scopes.append(set())
        elif kind in SCOPE_ENDS:
            if len(scopes) > 1:
                scopes.pop()
        elif kind == S_LOCAL:
            name = symbols[body + 6 : symbols.index(b"\0", body + 6)]
            scopes[-1].add((symbols[body : body + 4], name))
        elif kind == S_REGREL32:
            # A second description of a parameter: the stack slot reserved for it,
            # which optimized code leaves uninitialized.
            name = symbols[body + 10 : symbols.index(b"\0", body + 10)]
            if (symbols[body + 4 : body + 8], name) in scopes[-1]:
                yield offset + 2, S_SKIP
        elif kind in (S_DEFRANGE_REGISTER, S_DEFRANGE_SUBFIELD_REGISTER):
            register = whole_register(struct.unpack_from("<H", symbols, body)[0])
            if register is not None:
                yield body, register
        offset += 2 + length


def corrected_symbols(original, folder):
    """Path of a corrected copy of the PDB `original`, made again after each build."""
    copy = os.path.join(folder, os.path.basename(original))
    built = os.stat(original)
    if os.path.exists(copy):
        made = os.stat(copy)
        if (made.st_size, made.st_mtime_ns) == (built.st_size, built.st_mtime_ns):
            return copy

    os.makedirs(folder, exist_ok=True)
    with open(os.path.join(folder, ".gitignore"), "w", encoding="utf-8") as file:
        file.write("*\n")
    partial = copy + ".partial"
    try:
        shutil.copyfile(original, partial)
        # Mapped, not read: the PDBs of large engine modules exceed a gigabyte.
        with open(partial, "r+b") as file, mmap.mmap(file.fileno(), 0) as data:
            correct_symbols(data)
        os.utime(partial, ns=(built.st_atime_ns, built.st_mtime_ns))
        os.replace(partial, copy)
    finally:
        if os.path.exists(partial):
            os.remove(partial)
    return copy


def correct_symbols(data):
    """Applies the corrections to `data`, the writable contents of a PDB."""
    signature = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0"
    if data[: len(signature)] != signature:
        raise ValueError("unknown PDB format")
    block_size, _, _, directory_size, _, map_block = struct.unpack_from("<6I", data, 32)

    def blocks_for(size):
        return (size + block_size - 1) // block_size

    def content(size, blocks):
        joined = b"".join(data[b * block_size : (b + 1) * block_size] for b in blocks)
        return joined[:size]

    directory = content(
        directory_size,
        struct.unpack_from("<%dI" % blocks_for(directory_size), data, map_block * block_size),
    )
    stream_count = struct.unpack_from("<I", directory)[0]
    streams = []
    position = 4 + 4 * stream_count
    for size in struct.unpack_from("<%dI" % stream_count, directory, 4):
        size = 0 if size == 0xFFFFFFFF else size
        count = blocks_for(size)
        streams.append((size, struct.unpack_from("<%dI" % count, directory, position)))
        position += 4 * count

    modules = content(*streams[3])
    position, end = 64, 64 + struct.unpack_from("<I", modules, 24)[0]
    while position < end:
        stream, symbols_size = struct.unpack_from("<HI", modules, position + 34)
        if stream != NO_STREAM and symbols_size:
            blocks = streams[stream][1]
            symbols = content(symbols_size, blocks)
            for offset, value in corrections(symbols, symbols_size):
                # Records are 4-byte aligned, so two bytes never straddle blocks.
                block = blocks[offset // block_size]
                struct.pack_into("<H", data, block * block_size + offset % block_size, value)
        position = modules.index(b"\0", modules.index(b"\0", position + 64) + 1) + 1
        position = (position + 3) & ~3


def add_module(target, path, folder):
    original = symbols_path(path)
    try:
        module = target.AddModule(path, None, None, corrected_symbols(original, folder))
        if module.IsValid() and module.GetNumCompileUnits():
            return module
        print("Using the original symbols of %s: the corrected copy did not load" % path)
    except (OSError, ValueError, IndexError, struct.error) as error:
        print("Using the original symbols of %s: %s" % (path, error))
    return target.AddModule(path, None, None)


def symbols_path(path):
    return os.path.splitext(path)[0] + ".pdb"


def set_symbol_readers(debugger, enabled):
    for reader in SYMBOL_READERS:
        action = "enable" if enabled else "disable"
        debugger.HandleCommand("plugin %s symbol-file.%s" % (action, reader))


def load_modules(target, paths):
    """Adds modules that aren't in the target yet, with their symbols."""
    for path in paths:
        module = add_module(target, path, os.path.join(session["project"], SYMBOLS_FOLDER))
        # Opens the PDB now, while its reader is still enabled.
        module.GetNumCompileUnits()
        loaded_symbols.append(module)


def find_engine_modules(names):
    """The paths of the engine modules that have symbols, and what is wrong with the others."""
    if not names:
        return [], []
    if not session.get("engine"):
        return [], ["This debug scenario doesn't name the engine; refresh the project model."]
    found = engine_modules(session["engine"], session["engine_manifest"], names)
    paths, problems = [], []
    for name in names:
        path = found.get(name.lower())
        if not path:
            problems.append("No built engine module is called %s." % name)
        elif not os.path.isfile(symbols_path(path)):
            problems.append(
                "%s has no symbols. For an engine from the Epic Games Launcher, add "
                '"Editor symbols for debugging" in its options.' % name
            )
        elif path not in paths:
            paths.append(path)
    return paths, problems


def unreal_project_symbols(debugger, command, context, result, _):
    arguments = shlex.split(command, posix=True)
    project_folder, manifest_name = arguments[:2]
    session.clear()
    modules = project_modules(project_folder, manifest_name)
    if not modules:
        # Without symbols no breakpoint would work, so keep LLDB's defaults.
        result.AppendMessage("No built project modules found; loading all symbols.")
        return
    session["project"] = project_folder
    if len(arguments) >= 4:
        session["engine"], session["engine_manifest"] = arguments[2:4]
    debugger.HandleCommand("settings set target.preload-symbols false")
    target = context.GetTarget() or debugger.GetSelectedTarget()
    engine_paths, problems = find_engine_modules(chosen_engine_modules(project_folder))
    loaded_symbols.clear()
    load_modules(target, modules + engine_paths)
    set_symbol_readers(debugger, False)
    for problem in problems:
        result.AppendMessage(problem)
    result.AppendMessage(
        "Loaded symbols for %d project and %d engine modules; other engine frames show names "
        "only. To step into an engine module, enter: unreal_engine_symbols <module>"
        % (len(modules), len(engine_paths))
    )


def module_in_target(target, path):
    wanted = os.path.basename(path).lower()
    for module in target.module_iter():
        if (module.GetFileSpec().GetFilename() or "").lower() == wanted:
            return module
    return None


def add_symbols(debugger, module, path):
    """Gives a module that is already in the target its symbols."""
    folder = os.path.join(session["project"], SYMBOLS_FOLDER)
    symbols = symbols_path(path)
    try:
        symbols = corrected_symbols(symbols, folder)
    except (OSError, ValueError, IndexError, struct.error) as error:
        print("Using the original symbols of %s: %s" % (path, error))
    # The path LLDB has for the module, which can differ from ours in case.
    loaded = module.GetFileSpec().fullpath
    # LLDB treats a backslash as an escape character.
    quoted = tuple(name.replace("\\", "/") for name in (loaded, symbols))
    output = lldb.SBCommandReturnObject()
    command = 'target symbols add -s "%s" "%s"' % quoted
    debugger.GetCommandInterpreter().HandleCommand(command, output)
    if not output.Succeeded() or not module.GetNumCompileUnits():
        return (output.GetError() or "").strip() or "LLDB could not read its symbols"
    loaded_symbols.append(module)
    return None


def unreal_engine_symbols(debugger, command, context, result, _):
    """Loads the symbols of engine modules, to step into them: unreal_engine_symbols Engine"""
    names = shlex.split(command, posix=True)
    if not names:
        result.SetError("Name one or more engine modules, such as: unreal_engine_symbols Engine")
        return
    if not session:
        result.SetError(
            "Nothing to add: this session loads all symbols, or isn't a UE: Debug scenario."
        )
        return
    target = context.GetTarget() or debugger.GetSelectedTarget()
    paths, problems = find_engine_modules(names)
    loaded = []
    set_symbol_readers(debugger, True)
    try:
        for path in paths:
            module = module_in_target(target, path)
            if not module:
                load_modules(target, [path])
            elif not module.GetNumCompileUnits():
                problem = add_symbols(debugger, module, path)
                if problem:
                    problems.append("%s: %s" % (path, problem))
                    continue
            loaded.append(os.path.basename(path))
    finally:
        # Even after an error, or LLDB would read every module loaded from here on.
        set_symbol_readers(debugger, False)
    if loaded:
        result.AppendMessage(
            "Symbols are loaded for %s. To load them in every session, list the module in %s."
            % (", ".join(loaded), ENGINE_MODULES_FILE.replace("\\", "/"))
        )
    if problems:
        result.SetError("\n".join(problems))


# Reading memory


def read(value, address, size):
    if not address or size <= 0:
        return None
    error = lldb.SBError()
    data = value.GetProcess().ReadMemory(address, size, error)
    return data if error.Success() else None


def unpack(value, address, layout):
    data = read(value, address, struct.calcsize(layout))
    return struct.unpack(layout, data) if data else None


def wide_text(value, address, count):
    data = read(value, address, min(count, MAX_CHARACTERS) * 2)
    return data.decode("utf-16-le", "replace").rstrip("\0") if data else None


def referent(value):
    value_type = value.GetType()
    if value_type.IsReferenceType() or value_type.IsPointerType():
        return value.Dereference()
    return value


def address_of(value):
    address = referent(value.GetNonSyntheticValue()).GetLoadAddress()
    return 0 if address == lldb.LLDB_INVALID_ADDRESS else address


# Types

loaded_symbols = []


def symbol_modules(value):
    """Modules to look types up in; searching every engine module is slow."""
    module = value.GetFrame().GetModule()
    return ([module] if module.IsValid() else []) + loaded_symbols


def find_named_type(value, name):
    for module in symbol_modules(value):
        found = module.FindFirstType(name)
        if found.IsValid():
            return found
    return lldb.SBType()


def template_arguments(type_name):
    arguments, depth, current = [], 0, ""
    for character in type_name[type_name.find("<") + 1 : type_name.rfind(">")]:
        if character == "," and depth == 0:
            arguments.append(current.strip())
            current = ""
            continue
        depth += {"<": 1, "(": 1, ">": -1, ")": -1}.get(character, 0)
        current += character
    return arguments + [current.strip()]


BASIC_TYPES = {
    "bool": lldb.eBasicTypeBool,
    "char": lldb.eBasicTypeChar,
    "signed char": lldb.eBasicTypeSignedChar,
    "unsigned char": lldb.eBasicTypeUnsignedChar,
    "wchar_t": lldb.eBasicTypeWChar,
    "short": lldb.eBasicTypeShort,
    "unsigned short": lldb.eBasicTypeUnsignedShort,
    "int": lldb.eBasicTypeInt,
    "unsigned int": lldb.eBasicTypeUnsignedInt,
    "__int64": lldb.eBasicTypeLongLong,
    "long long": lldb.eBasicTypeLongLong,
    "unsigned __int64": lldb.eBasicTypeUnsignedLongLong,
    "unsigned long long": lldb.eBasicTypeUnsignedLongLong,
    "float": lldb.eBasicTypeFloat,
    "double": lldb.eBasicTypeDouble,
}


def find_type(value, name):
    pointers = 0
    name = name.strip()
    while name.endswith("*"):
        name = name[:-1].strip()
        pointers += 1
    for prefix in ("const ", "class ", "struct ", "enum "):
        if name.startswith(prefix):
            name = name[len(prefix) :]
    target = value.GetTarget()
    if name in BASIC_TYPES:
        found = target.GetBasicType(BASIC_TYPES[name])
    else:
        found = find_named_type(value, name)
    if not found.IsValid() and pointers:
        found = target.GetBasicType(lldb.eBasicTypeVoid)
    for _ in range(pointers):
        found = found.GetPointerType()
    return found


# Strings and names


def string_summary(value, _):
    return string_at(value, address_of(value))


def string_at(value, address):
    header = unpack(value, address, "<Qii")
    if not header:
        return "<unreadable>"
    data, count, capacity = header
    if count < 0 or count > capacity:
        return "<invalid>"
    characters = wide_text(value, data, count) if count else ""
    return "<unreadable>" if characters is None else '"%s"' % characters


class NameTable:
    def __init__(self, value, blocks, header_offset):
        self.blocks = blocks
        self.header_offset = header_offset
        self.stride = None
        # The spacing of entries varies by build and engine version. The table
        # always starts with "None" and "ByteProperty", which gives it away.
        first_block = unpack(value, blocks, "<Q")
        first_size = header_offset + 2 + len("None")
        for stride in (2, 4, 8):
            second = (first_size + stride - 1) // stride * stride + header_offset + 2
            if first_block and read(value, first_block[0] + second, 12) == b"ByteProperty":
                self.stride = stride
                break

    def text(self, value, index):
        block = unpack(value, self.blocks + 8 * (index >> 16), "<Q")
        if not block or not self.stride:
            return None
        entry = block[0] + (index & 0xFFFF) * self.stride + self.header_offset
        header = unpack(value, entry, "<H")
        if not header:
            return None
        # Without the comparison id, five bits of hash precede the length.
        length = header[0] >> (1 if self.header_offset else 6)
        if header[0] & 1:
            return wide_text(value, entry + 2, length)
        data = read(value, entry + 2, length)
        return data.decode("latin-1") if data else None


name_tables = {}


def name_table(value, header_offset):
    process_id = value.GetProcess().GetUniqueID()
    if process_id not in name_tables:
        blocks = 0
        for module in symbol_modules(value):
            variable = module.FindFirstGlobalVariable(value.GetTarget(), "GNameBlocksDebug")
            blocks = variable.GetValueAsUnsigned(0) if variable.IsValid() else 0
            if blocks:
                break
        table = NameTable(value, blocks, header_offset) if blocks else None
        if not table or not table.stride:
            return None
        name_tables[process_id] = table
    return name_tables[process_id]


def name_text(value, index, number, preserves_case):
    # Editor builds keep a comparison id at the start of each table entry.
    table = name_table(value, 4 if preserves_case else 0)
    name = table.text(value, index) if table else None
    if name is None:
        return None
    return "%s_%d" % (name, number - 1) if number else name


def name_summary(value, _):
    value = referent(value.GetNonSyntheticValue())
    # Editor builds keep the original case in a second index.
    display = value.GetChildMemberWithName("DisplayIndex")
    index = display if display.IsValid() else value.GetChildMemberWithName("ComparisonIndex")
    entry = index.GetChildMemberWithName("Value").GetValueAsUnsigned(0)
    number = value.GetChildMemberWithName("Number").GetValueAsUnsigned(0)
    name = name_text(value, entry, number, display.IsValid())
    return "<unreadable>" if name is None else "'%s'" % name


# Containers


def round_up(size, alignment):
    return (size + alignment - 1) // alignment * alignment


class Container:
    def __init__(self, value, _):
        self.value = referent(value)
        self.children = []

    def update(self):
        self.children = self.find_children()
        return False

    def num_children(self):
        return len(self.children)

    def has_children(self):
        return True

    def get_child_index(self, name):
        names = [child[0] for child in self.children]
        return names.index(name) if name in names else -1

    def get_child_at_index(self, index):
        if not 0 <= index < len(self.children):
            return None
        name, address, value_type = self.children[index]
        return self.value.CreateValueFromAddress(name, address, value_type)


class ArrayProvider(Container):
    def find_children(self):
        element = find_type(self.value, template_arguments(self.value.GetTypeName())[0])
        header = unpack(self.value, self.value.GetLoadAddress(), "<Qii")
        size = element.GetByteSize()
        if not header or not size or not 0 <= header[1] <= header[2]:
            return []
        count = min(header[1], MAX_ELEMENTS)
        return [("[%d]" % index, header[0] + size * index, element) for index in range(count)]


def sparse_array(value):
    """The data, slot count and capacity of a set's or map's elements, and which slots are used."""
    # TArray, then TBitArray: 16 inline bytes, a pointer used beyond those, and counts.
    header = unpack(value, value.GetLoadAddress(), "<Qii16sQi")
    if not header:
        return None
    data, count, capacity, inline_flags, flags_address, flag_count = header
    if not 0 <= count <= capacity or flag_count < count:
        return None
    flags = read(value, flags_address, (count + 7) // 8) if flags_address else inline_flags
    if count and (not flags or len(flags) * 8 < count):
        return None
    return data, [slot for slot in range(count) if flags[slot // 8] >> (slot % 8) & 1]


def is_sparse(value):
    pairs = value.GetChildMemberWithName("Pairs")
    elements = (pairs if pairs.IsValid() else value).GetNonSyntheticValue()
    return elements.GetChildMemberWithName("Elements").IsValid()


def slot_size(value, type_name, value_size, alignment):
    """The size of a set element: its value, a hash link and a hash index."""
    for template in ("TSparseSetElement<%s>", "TSetElement<%s>"):
        size = find_type(value, template % type_name).GetByteSize()
        if size:
            return size
    # Symbols leave out types the module doesn't use itself.
    return round_up(round_up(value_size, 4) + 8, max(alignment, 4))


class SetProvider(Container):
    def find_children(self):
        raw = self.value.GetNonSyntheticValue()
        name = template_arguments(raw.GetTypeName())[0]
        element = find_type(raw, name)
        slots = sparse_array(raw) if is_sparse(raw) else None
        if not slots or not element.GetByteSize():
            return []
        data, used = slots
        size = slot_size(raw, name, element.GetByteSize(), element.GetByteAlign())
        used = used[:MAX_ELEMENTS]
        return [("[%d]" % index, data + size * slot, element) for index, slot in enumerate(used)]


class MapProvider(Container):
    def find_children(self):
        raw = self.value.GetNonSyntheticValue()
        key_name, value_name = template_arguments(raw.GetTypeName())[:2]
        key = find_type(raw, key_name)
        mapped = find_type(raw, value_name)
        slots = sparse_array(raw) if is_sparse(raw) else None
        if not slots or not key.GetByteSize() or not mapped.GetByteSize():
            return []
        data, used = slots
        value_alignment = max(mapped.GetByteAlign(), 1)
        alignment = max(key.GetByteAlign(), value_alignment)
        value_offset = round_up(key.GetByteSize(), value_alignment)
        pair_size = round_up(value_offset + mapped.GetByteSize(), alignment)
        size = slot_size(raw, "TTuple<%s, %s>" % (key_name, value_name), pair_size, alignment)
        children = []
        for index, slot in enumerate(used[:MAX_ELEMENTS]):
            address = data + size * slot
            shown_key = self.value.CreateValueFromAddress("Key", address, key)
            label = shown_key.GetSummary() or shown_key.GetValue()
            name = "[%s]" % label if label else "[%d]" % index
            children.append((name, address + value_offset, mapped))
        return children


def array_summary(value, _):
    header = unpack(value, address_of(value), "<Qii")
    if not header:
        return "<unreadable>"
    return "Num=%d" % header[1] if 0 <= header[1] <= header[2] else "<invalid>"


def sparse_summary(value, _):
    raw = referent(value.GetNonSyntheticValue())
    if not is_sparse(raw):
        return "<unknown layout>"
    slots = sparse_array(raw)
    return "Num=%d" % len(slots[1]) if slots else "<invalid>"


# Unreal objects

OBJECTS_PER_CHUNK = 64 * 1024

member_offsets = {}
base_checks = {}


def member_offset(value, type_name, member):
    key = (type_name, member)
    if key not in member_offsets:
        fields = find_named_type(value, type_name).get_fields_array()
        offsets = [field.GetOffsetInBytes() for field in fields if field.GetName() == member]
        if not offsets:
            return None
        member_offsets[key] = offsets[0]
    return member_offsets[key]


def derives_from(value_type, base_name):
    key = (value_type.GetName(), base_name)
    if key not in base_checks:
        base_checks[key] = value_type.GetName() == base_name or any(
            derives_from(base.GetType(), base_name) for base in value_type.get_bases_array()
        )
    return base_checks[key]


def is_object_type(value_type, _):
    return value_type.IsPolymorphicClass() and derives_from(value_type, "UObjectBase")


def object_item(value, index):
    """The address stored in the engine's object table at `index`, and its serial number.

    None if the table can't be read, which happens early in startup.
    """
    item = find_named_type(value, "FUObjectItem")
    serial_offset = member_offset(value, "FUObjectItem", "SerialNumber")
    if not item.GetByteSize() or serial_offset is None:
        return None
    for module in symbol_modules(value):
        variable = module.FindFirstGlobalVariable(
            value.GetTarget(), "GObjectArrayForDebugVisualizers"
        )
        if not variable.IsValid():
            continue
        # The variable is a reference to the pointer to the table.
        pointer = unpack(value, variable.GetLoadAddress(), "<Q")
        table = unpack(value, pointer[0], "<Q") if pointer else None
        chunks = unpack(value, table[0], "<Qi") if table else None
        if not chunks:
            return None
        if not 0 <= index < chunks[1]:
            return 0, 0
        chunk = unpack(value, chunks[0] + 8 * (index // OBJECTS_PER_CHUNK), "<Q")
        if not chunk:
            return None
        address = chunk[0] + item.GetByteSize() * (index % OBJECTS_PER_CHUNK)
        serial = unpack(value, address + serial_offset, "<i")
        flags, stored = unpack(value, address, "<QQ") or (0, 0)
        if serial_offset < 16:
            # Packed items keep the pointer's low bits after the flags, the rest within them.
            stored = ((flags >> 32 & 0x3FFF) << 32 | stored & 0xFFFFFFFF) << 3
        return (stored, serial[0]) if serial else None
    return None


def name_at(value, address):
    display = member_offset(value, "FName", "DisplayIndex")
    comparison = member_offset(value, "FName", "ComparisonIndex")
    number = member_offset(value, "FName", "Number")
    if comparison is None:
        return None
    index = unpack(value, address + (comparison if display is None else display), "<I")
    suffix = unpack(value, address + number, "<I") if number is not None else (0,)
    if not index or not suffix:
        return None
    return name_text(value, index[0], suffix[0], display is not None)


def describe_object(value, address, is_actor):
    if not address:
        return "null"
    if address & 1:
        return "<not loaded yet>"
    offsets = [
        member_offset(value, "UObjectBase", member)
        for member in ("InternalIndex", "ClassPrivate", "NamePrivate")
    ]
    if None in offsets:
        return None
    index = unpack(value, address + offsets[0], "<i")
    item = object_item(value, index[0]) if index else None
    if not index or (item and item[0] != address):
        return "<not a valid object>"
    name = name_at(value, address + offsets[2])
    object_class = unpack(value, address + offsets[1], "<Q")
    class_name = name_at(value, object_class[0] + offsets[2]) if object_class else None
    if name is None:
        return None
    parts = ["Name='%s'" % name]
    label_offset = member_offset(value, "AActor", "ActorLabel") if is_actor else None
    if label_offset is not None:
        label = string_at(value, address + label_offset)
        if label and label.strip('"'):
            parts.insert(0, "Label=" + label)
    if class_name:
        parts.append("Class=" + class_name)
    return " ".join(parts)


def object_summary(value, _):
    value_type = value.GetType()
    is_pointer = value_type.IsPointerType()
    address = value.GetValueAsUnsigned(0) if is_pointer else address_of(value)
    if is_pointer:
        value_type = value_type.GetPointeeType()
    elif value_type.IsReferenceType():
        value_type = value_type.GetDereferencedType()
    is_actor = derives_from(value_type.GetUnqualifiedType(), "AActor")
    return describe_object(value, address, is_actor) or ""


def points_to_actor(value):
    arguments = template_arguments(referent(value).GetTypeName())
    return derives_from(find_type(value, arguments[0]), "AActor") if arguments[0] else False


def object_pointer_summary(value, _):
    pointer = unpack(value, address_of(value), "<Q")
    if not pointer:
        return "<unreadable>"
    return describe_object(value, pointer[0], points_to_actor(value)) or ""


def weak_pointer_summary(value, _):
    pointer = unpack(value, address_of(value), "<ii")
    if not pointer:
        return "<unreadable>"
    index, serial = pointer
    if not serial:
        return "null"
    item = object_item(value, index)
    if not item or not item[0] or item[1] != serial:
        return "<object destroyed>"
    return describe_object(value, item[0], points_to_actor(value)) or ""


# Maths

COMPONENTS = {
    "TVector2": ("X", "Y"),
    "TVector": ("X", "Y", "Z"),
    "TVector4": ("X", "Y", "Z", "W"),
    "TQuat": ("X", "Y", "Z", "W"),
    "TRotator": ("Pitch", "Yaw", "Roll"),
    "TIntPoint": ("X", "Y"),
    "TIntVector2": ("X", "Y"),
    "TIntVector3": ("X", "Y", "Z"),
    "FLinearColor": ("R", "G", "B", "A"),
}
NUMBER_LAYOUTS = {"double": "d", "float": "f", "int": "i"}


def labelled(labels, numbers):
    return " ".join("%s=%.7g" % pair for pair in zip(labels, numbers))


def numbers_in(value, layout):
    # Not from memory: small values are often held in registers.
    error = lldb.SBError()
    data = value.GetData().ReadRawData(error, 0, struct.calcsize(layout))
    return struct.unpack(layout, data) if error.Success() and data else None


def maths_summary(value, _):
    value = referent(value).GetNonSyntheticValue()
    name = value.GetType().GetCanonicalType().GetUnqualifiedType().GetName()
    template, _, arguments = name.rpartition("::")[2].partition("<")
    number = NUMBER_LAYOUTS.get(arguments.rstrip("> ") or "float")
    labels = COMPONENTS.get(template)
    if not number or not labels:
        return ""
    numbers = numbers_in(value, "<%d%s" % (len(labels), number))
    return "{%s}" % labelled(labels, numbers) if numbers else ""


def transform_summary(value, _):
    value = referent(value).GetNonSyntheticValue()
    is_float = "<float>" in value.GetType().GetCanonicalType().GetName()
    numbers = numbers_in(value, "<12" + ("f" if is_float else "d"))
    if not numbers:
        return ""
    return "{Translation={%s} Rotation={%s} Scale={%s}}" % (
        labelled("XYZ", numbers[4:7]),
        labelled("XYZW", numbers[:4]),
        labelled("XYZ", numbers[8:11]),
    )


def __lldb_init_module(debugger, _):
    # NVIDIA's shader compiler exports the function this feature puts a breakpoint
    # on, and calls it for every shader, so the editor all but stops while loading.
    debugger.HandleCommand("settings set plugin.jit-loader.gdb.enable off")
    debugger.HandleCommand("settings set target.process.thread.step-avoid-regexp " + STEP_OVER)
    for command in ("unreal_project_symbols", "unreal_engine_symbols"):
        debugger.HandleCommand("command script add -f %s.%s %s" % (__name__, command, command))

    def add(kind, function, pattern):
        debugger.HandleCommand(
            'type %s.%s -x "%s" -w unreal' % (kind, function, pattern)
        )

    summary = "summary add -F " + __name__
    add(summary, "string_summary", "^FString$")
    add(summary, "name_summary", "^FName$")
    add(summary, "object_pointer_summary", "^(TObjectPtr|TSubclassOf)<.+>$")
    add(summary, "weak_pointer_summary", "^(FWeakObjectPtr|TWeakObjectPtr<.+>)$")
    vector_types = "T(Vector[24]?|Quat|Rotator|Int(Point|Vector[23]))<[a-z]+>"
    add(summary, "maths_summary", "^(UE::Math::%s|FLinearColor)$" % vector_types)
    add(summary, "transform_summary", "^UE::Math::TTransform<[a-z]+>$")
    debugger.HandleCommand(
        "type summary add -F %s.object_summary -w unreal --recognizer-function %s.is_object_type"
        % (__name__, __name__)
    )
    for provider, describe, pattern in (
        ("ArrayProvider", "array_summary", r"^TArray<.+, ?TSizedDefaultAllocator<(32|64)> ?>$"),
        ("SetProvider", "sparse_summary", "^TSet<.+>$"),
        ("MapProvider", "sparse_summary", "^TMap<.+>$"),
    ):
        add("synthetic add -l " + __name__, provider, pattern)
        add("summary add -e -F " + __name__, describe, pattern)
    debugger.HandleCommand("type category enable unreal")
