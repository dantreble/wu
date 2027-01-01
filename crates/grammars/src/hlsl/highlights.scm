(identifier) @variable

(field_identifier) @property

(namespace_identifier) @namespace

(call_expression
  function: (qualified_identifier
    name: (identifier) @function))

(call_expression
  (qualified_identifier
    (identifier) @function.call))

(call_expression
  (qualified_identifier
    (qualified_identifier
      (identifier) @function.call)))

(call_expression
  (qualified_identifier
    (qualified_identifier
      (qualified_identifier
        (identifier) @function.call))))

((qualified_identifier
  (qualified_identifier
    (qualified_identifier
      (qualified_identifier
        (identifier) @function.call)))) @_parent
  (#has-ancestor? @_parent call_expression))

(call_expression
  function: (identifier) @function)

(call_expression
  function: (field_expression
    field: (field_identifier) @function))

(preproc_function_def
  name: (identifier) @function.special)

(template_function
  name: (identifier) @function)

(template_method
  name: (field_identifier) @function)

(function_declarator
  declarator: (identifier) @function)

(function_declarator
  declarator: (qualified_identifier
    name: (identifier) @function))

(function_declarator
  declarator: (field_identifier) @function)

(operator_name
  (identifier)? @operator) @function

(operator_name
  "<=>" @operator.spaceship)

(destructor_name
  (identifier) @function)

((namespace_identifier) @type
  (#match? @type "^[A-Z]"))

(auto) @type

(type_identifier) @type

type: (primitive_type) @type.builtin

(sized_type_specifier) @type.builtin

; GNU __attribute__
(attribute_specifier) @attribute

(attribute_specifier
  (argument_list
    (identifier) @attribute))

; C++11 [[attributes]]
(attribute
  prefix: (identifier) @attribute)

(attribute
  name: (identifier) @attribute)

; Shaders often name variables A, Q1 or M, so short names are not constants.
((identifier) @constant.builtin
  (#match? @constant.builtin "^(PI|_*[A-Z][A-Z\\d]*(_[A-Z\\d_]+|[A-Z\\d]{2}))$"))

(statement_identifier) @label

(this) @variable.builtin

"static_assert" @function.builtin

[
  "alignas"
  "alignof"
  "class"
  "concept"
  "consteval"
  "constexpr"
  "constinit"
  "decltype"
  "delete"
  "enum"
  "explicit"
  "export"
  "extern"
  "final"
  "friend"
  "import"
  "inline"
  "module"
  "namespace"
  "new"
  "noexcept"
  "operator"
  "override"
  "private"
  "protected"
  "public"
  "requires"
  "sizeof"
  "struct"
  "template"
  "thread_local"
  "typedef"
  "typename"
  "union"
  "using"
  "virtual"
  (storage_class_specifier)
  (type_qualifier)
] @keyword

[
  "break"
  "case"
  "catch"
  "co_await"
  "co_return"
  "co_yield"
  "continue"
  "default"
  "do"
  "else"
  "for"
  "goto"
  "if"
  "return"
  "switch"
  "throw"
  "try"
  "while"
] @keyword.control

[
  "#define"
  "#elif"
  "#elifdef"
  "#elifndef"
  "#else"
  "#endif"
  "#if"
  "#ifdef"
  "#ifndef"
  "#include"
  (preproc_directive)
] @keyword.preproc @preproc

(comment) @comment

[
  (true)
  (false)
] @boolean

[
  (null)
  "nullptr"
] @constant.builtin

(number_literal) @number

[
  (string_literal)
  (system_lib_string)
  (char_literal)
  (raw_string_literal)
] @string

(escape_sequence) @string.escape

[
  ","
  ":"
  "::"
  ";"
  (raw_string_delimiter)
] @punctuation.delimiter

[
  "{"
  "}"
  "("
  ")"
  "["
  "]"
] @punctuation.bracket

[
  "."
  ".*"
  "->*"
  "~"
  "-"
  "--"
  "-="
  "->"
  "="
  "!"
  "!="
  "|"
  "|="
  "||"
  "^"
  "^="
  "&"
  "&="
  "&&"
  "+"
  "++"
  "+="
  "*"
  "*="
  "/"
  "/="
  "%"
  "%="
  "<<"
  "<<="
  ">>"
  ">>="
  "<"
  "=="
  ">"
  "<="
  ">="
  "?"
  "and"
  "and_eq"
  "bitand"
  "bitor"
  "compl"
  "not"
  "not_eq"
  "or"
  "or_eq"
  "xor"
  "xor_eq"
] @operator

"<=>" @operator.spaceship

(binary_expression
  operator: "<=>" @operator.spaceship)

(conditional_expression
  ":" @operator)

(user_defined_literal
  (literal_suffix) @operator)

; HLSL
[
  "cbuffer"
  (qualifiers)
] @keyword

[
  "in"
  "out"
  "inout"
] @keyword

(discard_statement
  "discard" @keyword.control)

; Attributes: [numthreads(8, 8, 1)], [branch], [unroll]
(hlsl_attribute
  (identifier) @attribute)

(hlsl_attribute
  (call_expression
    function: (identifier) @attribute))

; Semantics and registers: float4 Position : SV_POSITION, Texture2D T : register(t0)
(semantics
  (identifier) @attribute)

(semantics
  (call_expression
    function: (identifier) @attribute))

(bitfield_clause
  (identifier) @attribute)

; Scalar, vector and matrix types. The parser reads constructors such as
; float4(0, 0, 0, 1) as calls, so they are matched as plain identifiers too.
([
  (type_identifier)
  (identifier)
] @type.builtin
  (#match? @type.builtin "^(void|bool|int|uint|dword|half|float|double|min16float|min10float|min16int|min12int|min16uint|(float|int|uint)(16|32|64)_t)([1-4](x[1-4])?)?$"))

; Resource types, as templates or on their own.
((type_identifier) @type.builtin
  (#match? @type.builtin "^((RW|RasterizerOrdered|Globally)?(Buffer|ByteAddressBuffer|StructuredBuffer|Texture[123]D(Array)?)|FeedbackTexture2D(Array)?|Texture2DMS(Array)?|TextureCube(Array)?|(Append|Consume)StructuredBuffer|ConstantBuffer|TextureBuffer|SamplerState|SamplerComparisonState|RaytracingAccelerationStructure|RayDesc|RayQuery|BuiltInTriangleIntersectionAttributes|(Point|Line|Triangle)Stream|(Input|Output)Patch|vector|matrix)$"))

; Intrinsic functions.
(call_expression
  function: [
    (identifier) @function.builtin
    (template_function
      name: (identifier) @function.builtin)
  ]
  (#match? @function.builtin "^(abs|acos|all|any|as(double|float|float16|int|int16|uint|uint16)|asin|atan2?|ceil|clamp|clip|cosh?|countbits|cross|dd[xy](_coarse|_fine)?|degrees|determinant|distance|dot|dst|exp2?|f16tof32|f32tof16|faceforward|firstbit(high|low)|floor|fma|fmod|frac|frexp|fwidth|is(finite|inf|nan)|ldexp|length|lerp|lit|log(2|10)?|mad|max|min|modf|msad4|mul|normalize|pow|radians|rcp|reflect|refract|reversebits|round|rsqrt|saturate|select|sign|sincos|sinh?|smoothstep|sqrt|step|tanh?|transpose|trunc|(All|Group|Device)MemoryBarrier(WithGroupSync)?|Interlocked(Add|And|CompareExchange|CompareStore|Exchange|Max|Min|Or|Xor)|NonUniformResourceIndex|Wave(Active|Prefix|Read|Get|Is|Multi)[A-Za-z]+|Quad(Read|Any|All)[A-Za-z]*|TraceRay|TraceRayInline|ReportHit|CallShader|IgnoreHit|AcceptHitAndEndSearch|DispatchMesh|SetMeshOutputCounts|(DispatchRays|WorldRay|ObjectRay)(Index|Dimensions|Origin|Direction)|Ray(TMin|TCurrent|Flags)|HitKind|Instance(ID|Index)|PrimitiveIndex)$"))

; Unreal's control flow macros, such as `BRANCH if (...)`. The parser reads the
; macro as a type, and the keyword after it as the name being declared.
([
  (identifier)
  (type_identifier)
] @attribute
  (#any-of? @attribute
    "BRANCH" "FLATTEN" "UNROLL" "UNROLL_N" "LOOP" "FASTOPT" "ALLOW_UAV_CONDITION" "FORCECASE" "CALL"))

([
  (identifier)
  (type_identifier)
] @keyword.control
  (#any-of? @keyword.control "if" "else" "for" "while" "do" "switch" "return"))
