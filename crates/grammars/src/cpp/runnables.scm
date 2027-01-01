; Tag the main function
((function_definition
  declarator: (function_declarator
    declarator: (identifier) @run)) @_cpp-main
  (#eq? @run "main")
  (#set! tag cpp-main))

; Unreal Engine automation tests. Projects provide the tasks for these tags.
((call_expression
  function: (identifier) @run
  arguments: (argument_list
    [
      (string_literal
        (string_content) @unreal_test)
      (call_expression
        function: (identifier) @_text
        arguments: (argument_list
          (string_literal
            (string_content) @unreal_test))
        (#eq? @_text "TEXT"))
    ])) @_unreal-automation-test
  (#any-of? @run
    "IMPLEMENT_SIMPLE_AUTOMATION_TEST" "IMPLEMENT_CUSTOM_SIMPLE_AUTOMATION_TEST"
    "IMPLEMENT_NETWORKED_AUTOMATION_TEST")
  (#set! tag unreal-automation-test))

; These macros define several tests, named after the one in the macro.
((call_expression
  function: (identifier) @run
  arguments: (argument_list
    [
      (string_literal
        (string_content) @unreal_test)
      (call_expression
        function: (identifier) @_text
        arguments: (argument_list
          (string_literal
            (string_content) @unreal_test))
        (#eq? @_text "TEXT"))
    ])) @_unreal-automation-tests
  (#any-of? @run
    "IMPLEMENT_COMPLEX_AUTOMATION_TEST" "IMPLEMENT_CUSTOM_COMPLEX_AUTOMATION_TEST"
    "IMPLEMENT_BDD_AUTOMATION_TEST" "DEFINE_SPEC" "BEGIN_DEFINE_SPEC")
  (#set! tag unreal-automation-tests))
