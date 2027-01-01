(identifier) @variable

(field_identifier) @property

(namespace_identifier) @namespace

(concept_definition
  name: (identifier) @concept)

(requires_clause
  constraint: (template_type
    name: (type_identifier) @concept))

(module_name
  (identifier) @module)

(module_declaration
  name: (module_name
    (identifier) @module))

(import_declaration
  name: (module_name
    (identifier) @module))

(import_declaration
  partition: (module_partition
    (module_name
      (identifier) @module)))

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

((identifier) @constant.builtin
  (#match? @constant.builtin "^_*[A-Z][A-Z\\d_]*$"))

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

; Unreal Engine reflection macros: UCLASS(MinimalAPI, meta=(DisplayName="A")).
; They have no trailing semicolon, so the parser reads them as calls,
; declarations or errors depending on what surrounds them.
([
  (call_expression
    function: (identifier) @_macro
    arguments: (argument_list
      [
        (identifier) @attribute
        (assignment_expression
          left: (identifier) @attribute)
      ]))
  (field_initializer
    (field_identifier) @_macro
    (argument_list
      [
        (identifier) @attribute
        (assignment_expression
          left: (identifier) @attribute)
      ]))
]
  (#any-of? @_macro
    "UCLASS" "USTRUCT" "UENUM" "UINTERFACE" "UPROPERTY" "UFUNCTION" "UDELEGATE" "UPARAM" "UMETA"))

([
  (function_declarator
    declarator: [
      (identifier)
      (field_identifier)
    ] @_macro
    parameters: (parameter_list
      [
        (parameter_declaration
          type: (type_identifier) @attribute)
        (optional_parameter_declaration
          type: (type_identifier) @attribute)
      ]))
  (parameter_declaration
    type: (type_identifier) @_macro
    [
      (abstract_function_declarator
        parameters: (parameter_list
          [
            (parameter_declaration
              type: (type_identifier) @attribute)
            (optional_parameter_declaration
              type: (type_identifier) @attribute)
          ]))
      (ERROR
        (parameter_list
          [
            (parameter_declaration
              type: (type_identifier) @attribute)
            (optional_parameter_declaration
              type: (type_identifier) @attribute)
          ]))
    ])
]
  (#any-of? @_macro
    "UCLASS" "USTRUCT" "UENUM" "UINTERFACE" "UPROPERTY" "UFUNCTION" "UDELEGATE" "UPARAM" "UMETA"))

([
  (field_declaration
    (type_identifier) @_macro
    .
    (parenthesized_declarator
      (field_identifier) @attribute))
  (ERROR
    (type_identifier) @_macro
    .
    (parenthesized_declarator
      (field_identifier) @attribute))
]
  (#any-of? @_macro
    "UCLASS" "USTRUCT" "UENUM" "UINTERFACE" "UPROPERTY" "UFUNCTION" "UDELEGATE" "UPARAM" "UMETA"))

; Metadata keys. A comma list nests one level per key, and queries cannot
; recurse, so keys after the tenth keep their default colour.
([
  (call_expression
    function: (identifier) @_macro
    arguments: (argument_list
      (assignment_expression
        left: (identifier) @_meta
        right: (parenthesized_expression [
          (identifier) @attribute
          (assignment_expression
            left: (identifier) @attribute)
          (comma_expression [
            (identifier) @attribute
            (assignment_expression
              left: (identifier) @attribute)
            (comma_expression [
              (identifier) @attribute
              (assignment_expression
                left: (identifier) @attribute)
              (comma_expression [
                (identifier) @attribute
                (assignment_expression
                  left: (identifier) @attribute)
                (comma_expression [
                  (identifier) @attribute
                  (assignment_expression
                    left: (identifier) @attribute)
                  (comma_expression [
                    (identifier) @attribute
                    (assignment_expression
                      left: (identifier) @attribute)
                    (comma_expression [
                      (identifier) @attribute
                      (assignment_expression
                        left: (identifier) @attribute)
                      (comma_expression [
                        (identifier) @attribute
                        (assignment_expression
                          left: (identifier) @attribute)
                        (comma_expression [
                          (identifier) @attribute
                          (assignment_expression
                            left: (identifier) @attribute)
                        ])
                      ])
                    ])
                  ])
                ])
              ])
            ])
          ])
        ]))))
  (field_initializer
    (field_identifier) @_macro
    (argument_list
      (assignment_expression
        left: (identifier) @_meta
        right: (parenthesized_expression [
          (identifier) @attribute
          (assignment_expression
            left: (identifier) @attribute)
          (comma_expression [
            (identifier) @attribute
            (assignment_expression
              left: (identifier) @attribute)
            (comma_expression [
              (identifier) @attribute
              (assignment_expression
                left: (identifier) @attribute)
              (comma_expression [
                (identifier) @attribute
                (assignment_expression
                  left: (identifier) @attribute)
                (comma_expression [
                  (identifier) @attribute
                  (assignment_expression
                    left: (identifier) @attribute)
                  (comma_expression [
                    (identifier) @attribute
                    (assignment_expression
                      left: (identifier) @attribute)
                    (comma_expression [
                      (identifier) @attribute
                      (assignment_expression
                        left: (identifier) @attribute)
                      (comma_expression [
                        (identifier) @attribute
                        (assignment_expression
                          left: (identifier) @attribute)
                        (comma_expression [
                          (identifier) @attribute
                          (assignment_expression
                            left: (identifier) @attribute)
                        ])
                      ])
                    ])
                  ])
                ])
              ])
            ])
          ])
        ]))))
]
  (#any-of? @_macro
    "UCLASS" "USTRUCT" "UENUM" "UINTERFACE" "UPROPERTY" "UFUNCTION" "UDELEGATE" "UPARAM" "UMETA")
  (#any-of? @_meta "meta" "Meta"))

([
  (function_declarator
    declarator: [
      (identifier)
      (field_identifier)
    ] @_macro
    parameters: (parameter_list
      (optional_parameter_declaration
        type: (type_identifier) @_meta
        default_value: (parenthesized_expression [
          (identifier) @attribute
          (assignment_expression
            left: (identifier) @attribute)
          (comma_expression [
            (identifier) @attribute
            (assignment_expression
              left: (identifier) @attribute)
            (comma_expression [
              (identifier) @attribute
              (assignment_expression
                left: (identifier) @attribute)
              (comma_expression [
                (identifier) @attribute
                (assignment_expression
                  left: (identifier) @attribute)
                (comma_expression [
                  (identifier) @attribute
                  (assignment_expression
                    left: (identifier) @attribute)
                  (comma_expression [
                    (identifier) @attribute
                    (assignment_expression
                      left: (identifier) @attribute)
                    (comma_expression [
                      (identifier) @attribute
                      (assignment_expression
                        left: (identifier) @attribute)
                      (comma_expression [
                        (identifier) @attribute
                        (assignment_expression
                          left: (identifier) @attribute)
                        (comma_expression [
                          (identifier) @attribute
                          (assignment_expression
                            left: (identifier) @attribute)
                        ])
                      ])
                    ])
                  ])
                ])
              ])
            ])
          ])
        ]))))
  (parameter_declaration
    type: (type_identifier) @_macro
    [
      (abstract_function_declarator
        parameters: (parameter_list
          (optional_parameter_declaration
            type: (type_identifier) @_meta
            default_value: (parenthesized_expression [
              (identifier) @attribute
              (assignment_expression
                left: (identifier) @attribute)
              (comma_expression [
                (identifier) @attribute
                (assignment_expression
                  left: (identifier) @attribute)
                (comma_expression [
                  (identifier) @attribute
                  (assignment_expression
                    left: (identifier) @attribute)
                  (comma_expression [
                    (identifier) @attribute
                    (assignment_expression
                      left: (identifier) @attribute)
                    (comma_expression [
                      (identifier) @attribute
                      (assignment_expression
                        left: (identifier) @attribute)
                      (comma_expression [
                        (identifier) @attribute
                        (assignment_expression
                          left: (identifier) @attribute)
                        (comma_expression [
                          (identifier) @attribute
                          (assignment_expression
                            left: (identifier) @attribute)
                          (comma_expression [
                            (identifier) @attribute
                            (assignment_expression
                              left: (identifier) @attribute)
                            (comma_expression [
                              (identifier) @attribute
                              (assignment_expression
                                left: (identifier) @attribute)
                            ])
                          ])
                        ])
                      ])
                    ])
                  ])
                ])
              ])
            ]))))
      (ERROR
        (parameter_list
          (optional_parameter_declaration
            type: (type_identifier) @_meta
            default_value: (parenthesized_expression [
              (identifier) @attribute
              (assignment_expression
                left: (identifier) @attribute)
              (comma_expression [
                (identifier) @attribute
                (assignment_expression
                  left: (identifier) @attribute)
                (comma_expression [
                  (identifier) @attribute
                  (assignment_expression
                    left: (identifier) @attribute)
                  (comma_expression [
                    (identifier) @attribute
                    (assignment_expression
                      left: (identifier) @attribute)
                    (comma_expression [
                      (identifier) @attribute
                      (assignment_expression
                        left: (identifier) @attribute)
                      (comma_expression [
                        (identifier) @attribute
                        (assignment_expression
                          left: (identifier) @attribute)
                        (comma_expression [
                          (identifier) @attribute
                          (assignment_expression
                            left: (identifier) @attribute)
                          (comma_expression [
                            (identifier) @attribute
                            (assignment_expression
                              left: (identifier) @attribute)
                            (comma_expression [
                              (identifier) @attribute
                              (assignment_expression
                                left: (identifier) @attribute)
                            ])
                          ])
                        ])
                      ])
                    ])
                  ])
                ])
              ])
            ]))))
    ])
]
  (#any-of? @_macro
    "UCLASS" "USTRUCT" "UENUM" "UINTERFACE" "UPROPERTY" "UFUNCTION" "UDELEGATE" "UPARAM" "UMETA")
  (#any-of? @_meta "meta" "Meta"))

([
  (identifier)
  (type_identifier)
  (field_identifier)
] @constant.builtin
  (#any-of? @constant.builtin
    "UCLASS" "USTRUCT" "UENUM" "UINTERFACE" "UPROPERTY" "UFUNCTION" "UDELEGATE" "UPARAM" "UMETA"))
