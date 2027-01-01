(comment) @comment

(section_name) @type

[
  (key)
  (field_name)
] @property

[
  (prefix)
  "="
] @operator

(text) @variable

[
  (string)
  (reference)
  (path)
] @string

(number) @number

(boolean) @boolean

(struct
  [
    "("
    ")"
  ] @punctuation.bracket)

(section_header
  [
    "["
    "]"
  ] @punctuation.bracket)

"," @punctuation.delimiter

; Unreal's localized text: NSLOCTEXT("Namespace", "Key", "Text")
((text) @function
  .
  (struct)
  (#any-of? @function "NSLOCTEXT" "LOCTEXT" "INVTEXT" "LOCTABLE"))
