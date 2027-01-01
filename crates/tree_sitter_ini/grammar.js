/// <reference types="tree-sitter-cli/dsl" />
// @ts-check

// INI files, including the syntax of Unreal Engine's config files:
//
//   [/Script/Engine.Engine]
//   +ActiveClassRedirects=(OldClassName="Door",NewClassName="/Script/Game.Gate")
//
// Every line stands on its own, so that a malformed value cannot affect the
// lines after it. Values accept any text, balanced or not.
//
// To update `src/parser.c`, run `tree-sitter generate --abi 15` in this folder
// with version 0.25 of the tree-sitter command line tool.

module.exports = grammar({
  name: 'ini',

  // Unreal joins a line that ends with a backslash to the next one.
  extras: $ => [/[ \t\f\uFEFF]/, $.line_continuation],

  rules: {
    document: $ => seq(repeat($._line), repeat($.section)),

    section: $ => prec.right(seq($.section_header, repeat($._line))),

    section_header: $ => seq(
      '[',
      optional($.section_name),
      optional(seq(']', optional(choice($.comment, $._after_header)))),
      $._end,
    ),

    section_name: _ => /[^\]\s]+([ \t]+[^\]\s]+)*/,

    _after_header: _ => /[^\s;#][^\r\n]*/,

    _line: $ => choice(
      seq($.comment, $._end),
      $.setting,
      $._newline,
    ),

    // Only whole lines are comments: Unreal keeps a `;` after a value.
    comment: _ => /[;#][^\r\n]*/,

    setting: $ => seq(
      choice(
        $.prefix,
        $.key,
        seq(optional($.key), '=', optional($.value)),
        seq($.prefix, alias($._prefixed_key, $.key)),
        seq($.prefix, optional(alias($._prefixed_key, $.key)), '=', optional($.value)),
      ),
      $._end,
    ),

    prefix: _ => token(choice('+', '-', '.', '!', '@', '*', '^')),

    key: _ => /[^\s=\[;#+\-.!@*^][^\s=]*([ \t]+[^\s=]+)*/,

    // A prefix leaves no doubt that a key follows, so it may start with anything.
    _prefixed_key: _ => /[^\s=]+([ \t]+[^\s=]+)*/,

    value: $ => repeat1(choice($._item, '=', ')')),

    _item: $ => choice(
      $.struct,
      $.string,
      $.number,
      $.boolean,
      $.reference,
      $.path,
      $.text,
      ',',
    ),

    struct: $ => prec.right(seq(
      '(',
      repeat(choice($._item, $.field, '=')),
      optional(')'),
    )),

    field: $ => prec.right(1, seq(field('name', alias($.text, $.field_name)), '=')),

    // The second form accepts a string that ends with a backslash, such as a
    // Windows folder.
    string: _ => token(choice(
      /"([^"\\\r\n]|\\[^\r\n])*"/,
      /"[^"\r\n]*"/,
    )),

    number: _ => token(choice(
      /[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?[fF]?/,
      /0[xX][0-9a-fA-F]+/,
    )),

    boolean: _ => /[tT][rR][uU][eE]|[fF][aA][lL][sS][eE]/,

    // An object with its class: /Script/Engine.Texture2D'"/Game/Icon.Icon"'
    reference: _ => /[A-Za-z_\/][\w.\/\-]*'"?\/[^'"\r\n]*"?'/,

    // A class, asset or other object: /Script/Engine.Pawn
    path: _ => /\/[A-Za-z_]\w*\/[^\s=(),"';]*/,

    text: _ => token(choice(
      /([^\s=(),"\\]|\\[^\s=(),"])+/,
      '"',
      '\\',
    )),

    line_continuation: _ => /\\\r?\n/,

    _newline: _ => /\r?\n/,

    _end: $ => choice($._newline, '\0'),
  },
});
