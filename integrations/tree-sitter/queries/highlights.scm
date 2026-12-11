; Comments
(comment) @comment

; Keywords
[
  "import"
  "as"
  "let"
  "param"
  "group"
  "output"
] @keyword

[
  "if"
  "then"
  "else"
] @keyword.conditional

[
  "and"
  "or"
  "not"
] @keyword.operator

(phase_modifier) @keyword.modifier
(protected_modifier) @keyword.modifier
(explicit_modifier) @keyword.modifier
(large_modifier) @keyword.modifier

; Types
(scalar_type) @type.builtin

; Literals
(string) @string
(raw_string) @string
(heredoc_body) @string
(escape_sequence) @string.escape
(number) @number
(duration) @number
(boolean) @boolean
(null) @constant.builtin

; Interpolation
(interpolation
  "#{" @punctuation.special
  "}" @punctuation.special)

; Statements
(import_statement
  url: [(string) (raw_string)] @string.special
  alias: (identifier)? @namespace)

(let_statement
  name: (identifier) @variable)

(param_statement
  name: (identifier) @variable.parameter)

(parameter
  name: (identifier) @variable.parameter)

(group_statement
  name: (identifier) @function)

(output_statement
  name: (identifier) @variable)

; Targets
(target
  name: (identifier) @variable
  provider: (identifier) @namespace
  resource: (identifier) @type)

; Field assignments
(field_assignment
  name: (identifier) @property)

(named_argument
  name: (identifier) @variable.parameter)

(map_entry
  key: (identifier) @property)

(map_entry
  key: (string) @property)

; Function calls
(target_call
  name: (identifier) @variable)

(call
  name: (identifier) @function.call)

(call
  name: (provider_function
    (identifier) @namespace
    (identifier) @function.call))

; Pipes
(pipe_expression
  pipe: (identifier) @function.call)

(pipe_expression
  pipe: (provider_function
    (identifier) @namespace
    (identifier) @function.call))

; References
(reference
  (identifier) @variable)

(matrix_slice_ref
  name: (identifier) @variable)

(matrix_key_binding
  name: (identifier) @variable)

; Dotted identifiers in groups
(dotted_identifier
  (identifier) @variable)

(target_pattern) @variable

; Punctuation
[
  "{"
  "}"
  "["
  "]"
  "("
  ")"
] @punctuation.bracket

[
  "."
  ","
  "="
  ":"
] @punctuation.delimiter

[
  "|"
  "+"
  "=="
  "!="
] @operator
