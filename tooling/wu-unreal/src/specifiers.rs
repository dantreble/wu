//! Reflection specifiers understood by UnrealHeaderTool, with short docs.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Macro {
    Class,
    Struct,
    Enum,
    Interface,
    Property,
    Function,
    Param,
    Meta,
}

impl Macro {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "UCLASS" => Self::Class,
            "USTRUCT" => Self::Struct,
            "UENUM" => Self::Enum,
            "UINTERFACE" => Self::Interface,
            "UPROPERTY" => Self::Property,
            "UFUNCTION" => Self::Function,
            "UPARAM" => Self::Param,
            "UMETA" => Self::Meta,
            _ => return None,
        })
    }
}

pub struct Specifier {
    pub name: &'static str,
    pub doc: &'static str,
    /// Takes a value: `Category = "..."`.
    pub takes_value: bool,
}

const fn s(name: &'static str, doc: &'static str) -> Specifier {
    Specifier {
        name,
        doc,
        takes_value: false,
    }
}

const fn v(name: &'static str, doc: &'static str) -> Specifier {
    Specifier {
        name,
        doc,
        takes_value: true,
    }
}

pub const PROPERTY: &[Specifier] = &[
    s(
        "EditAnywhere",
        "Editable in property windows on archetypes and instances.",
    ),
    s(
        "EditDefaultsOnly",
        "Editable only on archetypes (class defaults), not on instances.",
    ),
    s(
        "EditInstanceOnly",
        "Editable only on instances, not on archetypes.",
    ),
    s(
        "VisibleAnywhere",
        "Visible in all property windows, but not editable.",
    ),
    s(
        "VisibleDefaultsOnly",
        "Visible only in archetype property windows, not editable.",
    ),
    s(
        "VisibleInstanceOnly",
        "Visible only in instance property windows, not editable.",
    ),
    s(
        "BlueprintReadWrite",
        "Blueprints can read and write this property.",
    ),
    s(
        "BlueprintReadOnly",
        "Blueprints can read but not write this property.",
    ),
    s(
        "BlueprintAssignable",
        "Multicast delegate: Blueprints can bind to it.",
    ),
    s(
        "BlueprintCallable",
        "Multicast delegate: Blueprints can call it.",
    ),
    s(
        "BlueprintAuthorityOnly",
        "Delegate only fires on the network authority.",
    ),
    v(
        "BlueprintGetter",
        "Names a UFUNCTION used as the Blueprint getter.",
    ),
    v(
        "BlueprintSetter",
        "Names a UFUNCTION used as the Blueprint setter; implies BlueprintReadWrite.",
    ),
    v(
        "Category",
        "Category in the details panel and Blueprint menus. Use | for subcategories.",
    ),
    s(
        "Replicated",
        "Replicated over the network. Register it in GetLifetimeReplicatedProps.",
    ),
    v(
        "ReplicatedUsing",
        "Replicated, and calls the named OnRep function on clients when it changes.",
    ),
    s(
        "NotReplicated",
        "Skip replication for this member of a replicated struct.",
    ),
    s(
        "Transient",
        "Not saved or loaded; zero-filled at load time.",
    ),
    s(
        "DuplicateTransient",
        "Reset to the class default when the object is duplicated.",
    ),
    s(
        "TextExportTransient",
        "Not exported to text formats such as copy/paste.",
    ),
    s(
        "NonPIEDuplicateTransient",
        "Reset on duplication, except when duplicating for Play In Editor.",
    ),
    s("SaveGame", "Included in SaveGame archives (ArIsSaveGame)."),
    s(
        "Config",
        "Saved to and loaded from the class's config file.",
    ),
    s(
        "GlobalConfig",
        "Like Config, but cannot be overridden in subclasses.",
    ),
    s(
        "Instanced",
        "Object property: each instance gets its own unique copy of the subobject.",
    ),
    s(
        "Export",
        "Object property: exported in full on copy/paste rather than as a reference.",
    ),
    s(
        "NoClear",
        "Hides the Clear button for object references in the editor.",
    ),
    s(
        "EditFixedSize",
        "Arrays: the user cannot change the array length in the editor.",
    ),
    s("Interp", "Can be animated by Sequencer / Matinee tracks."),
    s(
        "SimpleDisplay",
        "Shown in the details panel without expanding Advanced.",
    ),
    s(
        "AdvancedDisplay",
        "Shown in the Advanced section of the details panel.",
    ),
    s(
        "AssetRegistrySearchable",
        "Value is added to the asset registry tags for searching.",
    ),
    s(
        "SkipSerialization",
        "Not serialized, but can still be exported to text.",
    ),
    s("Localized", "Deprecated: values have a localized value."),
    s(
        "NonTransactional",
        "Changes are not included in undo/redo history.",
    ),
    s(
        "RepSkip",
        "Not replicated as part of a struct, but still serialized.",
    ),
    s(
        "FieldNotify",
        "Broadcasts a field notification when changed (MVVM / Viewmodels).",
    ),
    s(
        "Setter",
        "Use the C++ Set<Name> function when the property is set via reflection.",
    ),
    s(
        "Getter",
        "Use the C++ Get<Name> function when the property is read via reflection.",
    ),
    v(
        "meta",
        "Metadata keys: meta = (ClampMin = \"0\", EditCondition = \"bEnabled\").",
    ),
];

pub const FUNCTION: &[Specifier] = &[
    s("BlueprintCallable", "Callable from Blueprints."),
    s(
        "BlueprintPure",
        "Callable from Blueprints with no exec pins; must not change state.",
    ),
    s(
        "BlueprintImplementableEvent",
        "Declared in C++, implemented in Blueprints. No C++ body.",
    ),
    s(
        "BlueprintNativeEvent",
        "Blueprint-overridable with a C++ default in <Name>_Implementation.",
    ),
    s(
        "BlueprintAuthorityOnly",
        "Only runs on the network authority when called from Blueprints.",
    ),
    s(
        "BlueprintCosmetic",
        "Cosmetic: does not run on dedicated servers.",
    ),
    v(
        "BlueprintGetter",
        "Used as a property's Blueprint getter; implies BlueprintPure.",
    ),
    v(
        "BlueprintSetter",
        "Used as a property's Blueprint setter; implies BlueprintCallable.",
    ),
    v(
        "Category",
        "Category in Blueprint context menus. Use | for subcategories.",
    ),
    s(
        "CallInEditor",
        "Adds a button to the details panel that calls this function.",
    ),
    s("Exec", "Can be run from the in-game console."),
    s(
        "Server",
        "RPC that runs on the server. Implement <Name>_Implementation.",
    ),
    s(
        "Client",
        "RPC that runs on the owning client. Implement <Name>_Implementation.",
    ),
    s(
        "NetMulticast",
        "RPC that runs on the server and all clients.",
    ),
    s("Reliable", "RPC is guaranteed to arrive, in order."),
    s("Unreliable", "RPC may be dropped under bandwidth pressure."),
    s(
        "WithValidation",
        "RPC calls <Name>_Validate first; a false result disconnects the caller.",
    ),
    v("ServiceRequest", "Online service request RPC."),
    v("ServiceResponse", "Online service response RPC."),
    s(
        "SealedEvent",
        "Cannot be overridden in subclasses (events only).",
    ),
    s(
        "FieldNotify",
        "Function participates in field notifications (MVVM).",
    ),
    v(
        "meta",
        "Metadata keys: meta = (DisplayName = \"...\", WorldContext = \"WorldContextObject\").",
    ),
];

pub const CLASS: &[Specifier] = &[
    s(
        "Blueprintable",
        "Can be used as a base class for Blueprints.",
    ),
    s(
        "NotBlueprintable",
        "Cannot be used as a base class for Blueprints.",
    ),
    s(
        "BlueprintType",
        "Can be used as a variable type in Blueprints.",
    ),
    s(
        "NotBlueprintType",
        "Cannot be used as a variable type in Blueprints.",
    ),
    s("Abstract", "Cannot be placed or instanced directly."),
    s("Const", "All properties and functions are const."),
    v(
        "Config",
        "Config file name for Config properties: Config = Game.",
    ),
    s(
        "DefaultConfig",
        "Config properties save to the project's Default<Config>.ini.",
    ),
    s(
        "GlobalUserConfig",
        "Config properties save to the global user config.",
    ),
    s(
        "ProjectUserConfig",
        "Config properties save to the per-project user config.",
    ),
    s("Deprecated", "Class is deprecated; objects are not saved."),
    s(
        "EditInlineNew",
        "Objects can be created from the details panel for Instanced properties.",
    ),
    s(
        "NotEditInlineNew",
        "Cannot be created inline from the details panel.",
    ),
    s(
        "DefaultToInstanced",
        "Every property of this class type defaults to Instanced.",
    ),
    s("Placeable", "Can be placed in levels."),
    s("NotPlaceable", "Cannot be placed in levels."),
    s("Transient", "Objects of this class are never saved."),
    s("NonTransient", "Undoes an inherited Transient."),
    s(
        "MinimalAPI",
        "Only the type info is exported, not the functions.",
    ),
    v(
        "Within",
        "Objects can only exist inside an Outer of the given class: Within = OuterClass.",
    ),
    v(
        "ClassGroup",
        "Group in the editor's Add Component and class pickers.",
    ),
    s(
        "CollapseCategories",
        "Shows properties without category groups.",
    ),
    s(
        "DontCollapseCategories",
        "Undoes an inherited CollapseCategories.",
    ),
    v("HideCategories", "Categories hidden in the details panel."),
    v("ShowCategories", "Undoes inherited HideCategories."),
    v("AutoExpandCategories", "Categories expanded by default."),
    v("AutoCollapseCategories", "Categories collapsed by default."),
    s("HideDropdown", "Hidden from class pickers."),
    s("Intrinsic", "Declared in C++ only; no UHT-generated code."),
    v(
        "meta",
        "Metadata keys: meta = (BlueprintSpawnableComponent, DisplayName = \"...\").",
    ),
];

pub const STRUCT: &[Specifier] = &[
    s(
        "BlueprintType",
        "Can be used as a variable type in Blueprints.",
    ),
    s("Atomic", "Always serialized as a single unit."),
    s(
        "NoExport",
        "No autogenerated code; for UHT's own parsing only.",
    ),
    s("Immutable", "Only legal in Object.h; being phased out."),
    v(
        "meta",
        "Metadata keys: meta = (HasNativeMake = \"...\", HiddenByDefault).",
    ),
];

pub const ENUM: &[Specifier] = &[
    s(
        "BlueprintType",
        "Can be used as a variable type in Blueprints. Must be uint8-based.",
    ),
    s("Flags", "Bitflag enum; pair with meta = (Bitflags)."),
    v(
        "meta",
        "Metadata keys: meta = (Bitflags, UseEnumValuesAsMaskValuesInEditor = \"true\").",
    ),
];

pub const INTERFACE: &[Specifier] = &[
    s("Blueprintable", "Can be implemented by Blueprints."),
    s("NotBlueprintable", "Cannot be implemented by Blueprints."),
    s(
        "BlueprintType",
        "Can be used as a variable type in Blueprints.",
    ),
    s("MinimalAPI", "Only the type info is exported."),
    v(
        "meta",
        "Metadata keys: meta = (CannotImplementInterfaceInBlueprint).",
    ),
];

pub const PARAM: &[Specifier] = &[
    s(
        "ref",
        "Passed by reference shows as an input pin, not an output.",
    ),
    s("Const", "Parameter is const in Blueprints."),
    v("DisplayName", "Name shown on the Blueprint pin."),
];

pub const UMETA: &[Specifier] = &[
    v(
        "DisplayName",
        "Name shown in the editor for this enumerator.",
    ),
    v("ToolTip", "Tooltip for this enumerator."),
    s("Hidden", "Hidden from editor dropdowns."),
];

/// Keys valid inside `meta = (...)`.
pub const META: &[Specifier] = &[
    v("DisplayName", "Name shown in the editor and Blueprints."),
    v("ToolTip", "Tooltip text (defaults to the doc comment)."),
    v("ShortToolTip", "Short tooltip used in class pickers."),
    v("ClampMin", "Minimum value accepted in the editor."),
    v("ClampMax", "Maximum value accepted in the editor."),
    v("UIMin", "Minimum value of the slider."),
    v("UIMax", "Maximum value of the slider."),
    v(
        "Units",
        "Display units, e.g. \"cm\", \"Seconds\", \"Degrees\".",
    ),
    v(
        "EditCondition",
        "Expression that enables editing, e.g. \"bUseCustom\".",
    ),
    s(
        "EditConditionHides",
        "Hide the property instead of disabling it when EditCondition is false.",
    ),
    s(
        "InlineEditConditionToggle",
        "Bool shown inline as a checkbox next to the property that uses it.",
    ),
    s(
        "AllowPrivateAccess",
        "Exposes a private property to Blueprints.",
    ),
    s(
        "MakeEditWidget",
        "Shows a 3D widget for transform/vector properties.",
    ),
    v(
        "AllowedClasses",
        "Comma-separated classes allowed in an asset picker.",
    ),
    v(
        "DisallowedClasses",
        "Comma-separated classes excluded from an asset picker.",
    ),
    v("MetaClass", "Base class for FSoftClassPath pickers."),
    s(
        "ExposeOnSpawn",
        "Exposed as a pin on SpawnActor / Construct Object nodes.",
    ),
    v(
        "GetOptions",
        "Function that returns the allowed FName/FString values.",
    ),
    s(
        "BlueprintProtected",
        "Only callable from the owning Blueprint and subclasses.",
    ),
    s(
        "BlueprintPrivate",
        "Only callable from the owning Blueprint.",
    ),
    s(
        "BlueprintSpawnableComponent",
        "Component can be added from the Add Component menu.",
    ),
    v(
        "WorldContext",
        "Parameter that supplies the world context, e.g. \"WorldContextObject\".",
    ),
    v(
        "DefaultToSelf",
        "Parameter that defaults to Self in Blueprints.",
    ),
    v("HidePin", "Parameter pin hidden in Blueprints."),
    v(
        "AutoCreateRefTerm",
        "Reference parameters that get a default when unconnected.",
    ),
    v(
        "AdvancedDisplay",
        "Parameters (names or count) under the advanced arrow.",
    ),
    v(
        "Keywords",
        "Extra search keywords in the Blueprint action menu.",
    ),
    v(
        "CompactNodeTitle",
        "Shows the node in compact form with this title.",
    ),
    s(
        "DeprecatedFunction",
        "Marks a Blueprint function deprecated.",
    ),
    v("DeprecationMessage", "Message shown for deprecated items."),
    s("Bitflags", "Enum can be used as bitflags."),
    v("Bitmask", "Integer property edited as a bitmask."),
    v(
        "BitmaskEnum",
        "Enum that names the bits of a Bitmask property.",
    ),
    s(
        "ShowOnlyInnerProperties",
        "Struct shows its members without the struct header.",
    ),
    s("FullyExpand", "Struct is expanded by default."),
    v(
        "TitleProperty",
        "Member shown as the title of array elements.",
    ),
    v(
        "ArrayClamp",
        "Integer is clamped to a valid index of the named array.",
    ),
    s("NoResetToDefault", "Hides the reset-to-default arrow."),
    s(
        "MultiLine",
        "FString/FText edited in a multi-line text box.",
    ),
    s("PasswordField", "FString/FText value is masked."),
    s("ContentDir", "FDirectoryPath picker restricted to Content."),
    s(
        "RelativePath",
        "FDirectoryPath/FFilePath stored relative to the project.",
    ),
    v("FilePathFilter", "File extension filter for FFilePath."),
    s("HideAlphaChannel", "Hides alpha in colour pickers."),
    s("ScriptName", "Name used by scripting languages (Python)."),
    s(
        "BlueprintThreadSafe",
        "Function may be called from animation worker threads.",
    ),
    s("Latent", "Latent Blueprint action; pair with LatentInfo."),
    v("LatentInfo", "Parameter that receives FLatentActionInfo."),
    v(
        "ExpandEnumAsExecs",
        "Enum parameter becomes execution pins.",
    ),
    v(
        "ExpandBoolAsExecs",
        "Bool parameter becomes execution pins.",
    ),
    s("IsBindableEvent", "Delegate can be bound in Blueprints."),
    v(
        "BindWidget",
        "UMG: property binds to the widget of the same name.",
    ),
    s("BindWidgetOptional", "UMG: optional widget binding."),
    s(
        "BindWidgetAnim",
        "UMG: binds to the widget animation of the same name.",
    ),
];

pub fn for_macro(kind: Macro) -> &'static [Specifier] {
    match kind {
        Macro::Class => CLASS,
        Macro::Struct => STRUCT,
        Macro::Enum => ENUM,
        Macro::Interface => INTERFACE,
        Macro::Property => PROPERTY,
        Macro::Function => FUNCTION,
        Macro::Param => PARAM,
        Macro::Meta => UMETA,
    }
}
