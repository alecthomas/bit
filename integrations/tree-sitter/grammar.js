/// <reference types="tree-sitter-cli/dsl" />
// @ts-check

module.exports = grammar({
  name: 'bit',

  extras: $ => [/[ \t\r\n]+/, $.comment],

  word: $ => $.identifier,

  inline: $ => [$._function_name],

  externals: $ => [$._heredoc_label_eol, $._heredoc_end, $._heredoc_content],

  rules: {
    source_file: $ => repeat($._statement),

    // `#` before whitespace or end of line starts a comment, as in src/parser.rs.
    //
    // Without lookahead this also accepts reserved `#x`, which only affects
    // invalid input.
    comment: $ => /#([ \t\r][^\n]*)?/,

    _statement: $ => choice(
      $.import_statement,
      $.let_statement,
      $.param_statement,
      $.group_statement,
      $.output_statement,
      $.target,
    ),

    // ── Statements ──

    // `import "<host/path>" [as <identifier>]`
    // URL is a bare git path (e.g. `github.com/foo/bar`) or a relative
    // local path (`./modules/foo`). Optional alias overrides the
    // auto-derived provider name.
    import_statement: $ => seq(
      'import',
      field('url', choice($.string, $.raw_string)),
      optional(seq('as', field('alias', $.identifier))),
    ),

    let_statement: $ => seq(
      'let',
      field('name', $.identifier),
      optional(seq(':', field('type', $.type))),
      '=',
      field('value', $._expression),
    ),

    param_statement: $ => seq(
      'param',
      field('name', $.identifier),
      optional(seq(':', field('type', $.type))),
      optional(seq('=', field('default', $._expression))),
    ),

    group_statement: $ => seq(
      'group',
      field('name', $.identifier),
      optional(field('parameters', $.parameter_list)),
      '=',
      '[',
      optional(seq(
        $.group_member,
        repeat(seq(',', $.group_member)),
      )),
      ']',
    ),

    parameter_list: $ => seq(
      '(',
      optional(seq(
        $.parameter,
        repeat(seq(',', $.parameter)),
        optional(','),
      )),
      ')',
    ),

    parameter: $ => seq(
      field('name', $.identifier),
      optional(seq(':', field('type', $.type))),
      optional(seq('=', field('default', $._expression))),
    ),

    group_member: $ => choice(
      field('name', $.target_pattern),
      seq(
        field('name', $.dotted_identifier),
        optional(seq('[', $._matrix_key, repeat(seq(',', $._matrix_key)), ']')),
        optional(field('arguments', $.argument_list)),
      ),
    ),

    argument_list: $ => seq(
      '(',
      optional(seq(
        $.named_argument,
        repeat(seq(',', $.named_argument)),
        optional(','),
      )),
      ')',
    ),

    named_argument: $ => seq(
      field('name', $.identifier),
      '=',
      field('value', $._expression),
    ),

    target_argument_list: $ => seq(
      '(',
      $.named_argument,
      repeat(seq(',', $.named_argument)),
      optional(','),
      ')',
    ),

    output_statement: $ => seq(
      'output',
      field('name', $.identifier),
      '=',
      field('value', $._expression),
    ),

    // `protected`, `explicit`, and `large` are independent and may appear in
    // any order. `repeat(choice(...))` allows every ordering without baking
    // the ordering into the grammar; the real parser enforces uniqueness.
    target: $ => seq(
      optional(field('phase', $.phase_modifier)),
      repeat(choice(
        field('protected', $.protected_modifier),
        field('explicit', $.explicit_modifier),
        field('large', $.large_modifier),
      )),
      field('name', $.identifier),
      optional(field('matrix_keys', $.target_matrix_keys)),
      optional(field('parameters', $.parameter_list)),
      '=',
      field('provider', $.identifier),
      optional(seq('.', field('resource', $.identifier))),
      '{',
      repeat($.field_assignment),
      '}',
    ),

    phase_modifier: _ => choice('pre', 'post'),
    protected_modifier: _ => 'protected',
    explicit_modifier: _ => 'explicit',
    large_modifier: _ => 'large',

    target_matrix_keys: $ => seq(
      '[',
      $._target_matrix_key,
      repeat(seq(',', $._target_matrix_key)),
      ']',
    ),

    _target_matrix_key: $ => choice($.identifier, $.matrix_key_binding),

    // `key = expr`: the key's values are computed per combination of the
    // keys before it.
    matrix_key_binding: $ => seq(
      field('name', $.identifier),
      '=',
      field('values', $._expression),
    ),

    field_assignment: $ => seq(
      field('name', $.identifier),
      '=',
      field('value', $._expression),
      optional(','),
    ),

    dotted_identifier: $ => seq(
      $.identifier,
      repeat(seq('.', $.identifier)),
    ),

    // ── Types ──

    type: $ => prec.left(seq(
      $._type_atom,
      repeat(seq('|', $._type_atom)),
    )),

    _type_atom: $ => choice($.list_type, $.map_type, $.scalar_type),

    list_type: $ => seq('[', $.type, ']'),

    map_type: $ => seq('{', 'string', '=', $.type, '}'),

    scalar_type: _ => choice('string', 'number', 'int', 'bool', 'duration', 'path'),

    // ── Expressions ──

    _expression: $ => choice(
      $.if_expression,
      $._logical_expression,
    ),

    // `or` binds looser than `and`, which binds looser than `not`, which
    // binds looser than `+`. Negative precedences keep both below
    // add_expression's.
    _logical_expression: $ => choice(
      $.logical_expression,
      $._not_expression,
    ),

    logical_expression: $ => choice(
      prec.left(-2, seq(
        field('left', $._logical_expression),
        field('op', 'or'),
        field('right', $._logical_expression),
      )),
      prec.left(-1, seq(
        field('left', $._logical_expression),
        field('op', 'and'),
        field('right', $._logical_expression),
      )),
    ),

    _not_expression: $ => choice(
      $.not_expression,
      $._add_expression,
    ),

    not_expression: $ => seq('not', field('operand', $._not_expression)),

    if_expression: $ => prec.right(seq(
      'if', field('condition', $._expression),
      'then', field('then', $._expression),
      'else', field('else', $._expression),
    )),

    _add_expression: $ => choice(
      $.add_expression,
      $._cmp_expression,
    ),

    add_expression: $ => prec.left(1, seq(
      field('left', $._add_expression),
      '+',
      field('right', $._cmp_expression),
    )),

    _cmp_expression: $ => choice(
      $.binary_expression,
      $._pipe_expression,
    ),

    binary_expression: $ => prec.left(2, seq(
      field('left', $._pipe_expression),
      field('op', choice('==', '!=')),
      field('right', $._pipe_expression),
    )),

    _pipe_expression: $ => choice(
      $.pipe_expression,
      $._primary,
    ),

    pipe_expression: $ => prec.left(3, seq(
      field('value', $._pipe_expression),
      '|',
      field('pipe', $._function_name),
      optional(seq(
        '(',
        optional(seq(
          $._expression,
          repeat(seq(',', $._expression)),
        )),
        ')',
      )),
    )),

    _primary: $ => choice(
      $.string,
      $.raw_string,
      $.heredoc,
      $.duration,
      $.number,
      $.boolean,
      $.null,
      $.list,
      $.map,
      $.parenthesized_expression,
      $.target_call,
      $.call,
      $.target_pattern,
      $.reference,
    ),

    parenthesized_expression: $ => seq('(', $._expression, ')'),

    // ── Strings ──

    string: $ => seq(
      '"',
      repeat(choice(
        $._string_content,
        $._bare_hash,
        $.escape_sequence,
        $.interpolation,
      )),
      '"',
    ),

    _string_content: _ => token.immediate(prec(1, /[^"\\#]+/)),

    // A `#` that isn't followed by `{`; longest match prefers `#{`.
    //
    // Both outrank `comment`, which would otherwise win on length and swallow
    // the closing quote.
    _bare_hash: _ => token.immediate(prec(1, '#')),

    escape_sequence: _ => token.immediate(/\\./),

    interpolation: $ => seq(
      token.immediate(prec(1, '#{')),
      $._expression,
      '}',
    ),

    raw_string: _ => seq("'", /[^']*/, "'"),

    // Body is wrapped in its own node so `(heredoc_body) @string`
    // can mark the whole interior as a string scope while leaving
    // the `<<`/label/terminator markers (siblings of heredoc_body
    // inside heredoc) un-styled. With heredoc_content as a bare
    // sibling of interpolation, Zed's stack-based highlighter
    // failed to apply @variable to identifiers inside the second
    // and later interpolations (the @string scope from the
    // preceding sibling heredoc_content effectively leaked across
    // the boundary in Zed, though tree-sitter-highlight handled it
    // correctly). Mirroring tree-sitter-ruby's heredoc_body shape
    // fixes it.
    heredoc: $ => seq(
      $._heredoc_start,
      $._heredoc_label_eol,
      optional($.heredoc_body),
      $._heredoc_end,
    ),

    heredoc_body: $ => repeat1(choice($._heredoc_content, $.interpolation)),

    _heredoc_start: _ => token(seq('<<', optional('-'))),

    // ── Scalars ──

    number: _ => /\d+(\.\d+)?/,

    // Duration literals: `5s`, `500ms`, `1.5h` — longer unit suffixes
    // must come first so `ms` isn't read as `m` + `s`. Takes precedence
    // over `number` via tree-sitter's longest-match rule.
    duration: _ => token(prec(1, /\d+(\.\d+)?(ns|us|ms|s|m|h|d)/)),

    boolean: _ => choice('true', 'false'),

    null: _ => 'null',

    // ── Collections ──

    list: $ => seq(
      '[',
      optional(seq(
        $._expression,
        repeat(seq(',', $._expression)),
        optional(','),
      )),
      ']',
    ),

    map: $ => seq(
      '{',
      optional(seq(
        $.map_entry,
        repeat(seq(',', $.map_entry)),
        optional(','),
      )),
      '}',
    ),

    map_entry: $ => seq(
      field('key', choice($.identifier, $.string, $.raw_string)),
      optional(seq(':', field('type', $.type))),
      '=',
      field('value', $._expression),
    ),

    // ── Calls & References ──

    target_call: $ => seq(
      choice(
        seq(field('name', $.identifier), field('arguments', $.target_argument_list)),
        seq(field('slice', $.matrix_slice_ref), field('arguments', $.argument_list)),
      ),
      repeat(seq('.', field('field', $.identifier))),
    ),

    call: $ => seq(
      field('name', $._function_name),
      '(',
      optional(seq(
        $._expression,
        repeat(seq(',', $._expression)),
      )),
      ')',
    ),

    // Calls and pipes share this rule, so every callable function can be piped.
    _function_name: $ => choice($.identifier, $.provider_function),

    provider_function: $ => seq(
      $.identifier,
      '.',
      $.identifier,
    ),

    reference: $ => seq(
      choice($.matrix_slice_ref, $.identifier),
      repeat(seq('.', $.identifier)),
    ),

    matrix_slice_ref: $ => seq(
      field('name', $.identifier),
      '[',
      $._matrix_key,
      repeat(seq(',', $._matrix_key)),
      ']',
    ),

    _matrix_key: $ => $._expression,

    // ── Identifier ──

    identifier: _ => /[A-Za-z_][A-Za-z0-9_-]*/,

    // A dotted target name with at least one `*` wildcard: `lint-*`, `app.*`.
    // Each segment starts with a letter, `_`, or `*`.
    target_pattern: _ => token(seq(
      repeat(seq(/[A-Za-z_*][A-Za-z0-9_*-]*/, '.')),
      /([A-Za-z_][A-Za-z0-9_-]*)?\*[A-Za-z0-9_*-]*/,
      repeat(seq('.', /[A-Za-z_*][A-Za-z0-9_*-]*/)),
    )),
  },
});
