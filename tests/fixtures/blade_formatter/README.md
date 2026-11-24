# blade-formatter reference fixtures

The 322 input and expected-output pairs come from the inline assertions,
snapshots, and CLI fixture comparisons in [shufo/blade-formatter
1.44.6](https://github.com/shufo/blade-formatter/tree/92098fbdc2dbaa139d1c3bccf2ef1d48b47de037/__tests__).
The upstream MIT license is in [LICENSE](LICENSE). Each pair preserves the
strings used in the upstream comparison, including intentional whitespace and
line endings. CLI invocations exercising the same pair with the same effective
formatting options share a case. The corpus covers template output comparisons.
Upstream help, error-only, module-loading, and CLI plumbing tests are outside
that scope.

Run the reference suite or filter it by group or case name.

```sh
cargo test --test blade_formatter
cargo test --test blade_formatter builtin_directives::forelse
cargo test --test blade_formatter -- --list
```

These fixtures run by default as part of `cargo test` and are the main
formatting suite. Use upstream indentation and directive placement when
implementing formatter behavior. Each test compares bladefmt's stdout
to the expected bytes, then checks that formatting the matched output again
leaves it unchanged. Failures report the first differing line with whitespace
escaped.

For inputs with ambiguous boundaries, `expectPreserved` records the specific
reason in [cases.rs](cases.rs). The test exercises the same CLI path and
requires both unchanged source bytes and its skip diagnostic. The imported
expected output remains available alongside the input.

Fixture groups follow the upstream test filenames. The package import tests
contribute template comparisons under `imports` and `tailwind`. Each case has
a `<case>.input.blade` and a `<case>.expected.blade` file. The `.blade` suffix
protects the fixtures from bladefmt's recursive `.blade.php` file scan. To add
a case, place the two files in a group and register the name in [cases.rs](cases.rs).

The harness uses the upstream defaults of four-space indentation, a line width
of 120, and LF line endings, with the supported per-case settings translated
into bladefmt's config. [cases.rs](cases.rs) records explicit upstream
settings. When an option has no bladefmt mapping, the harness still checks
the bytes and reports the unmapped option. A byte match alone cannot pass a
case that depends on an unmapped option.
The harness disables Tailwind sorting unless a case enables it, matching
the options used to produce the reference outputs.

## Independently verified formatter output

A sibling `<case>.oxfmt.expected.blade` takes precedence when the pinned
Oxfmt CLI (0.79.0) verifies a difference in shared formatting, such as
CSS spacing, HTML line wrapping, or class order. The original
upstream bytes remain in `<case>.expected.blade`. The harness still requires
a bladefmt mapping for every upstream option the case uses.

For plain HTML, feed the input to Oxfmt with `--stdin-filepath input.html`
and the same line width, indentation, and line ending settings the harness
uses. Use the XHTML extension for templates with explicitly self-closing
components. For Blade blocks, put the body inside a plain HTML wrapper and
mark the directive positions with comments. Use a `<div>` in block markup
and a `<span>` inside a paragraph. For Blade in attribute values or inline
text, use markers that match the first-line width of the formatted fragment.
Reattach the Blade syntax after formatting the equivalent markup.

For JavaScript statement blocks, use braces for the Blade opening and closing
directives in an equivalent HTML script. Reattach the directives after
formatting. Use nested arrays when Blade controls the items of an array.
For the attribute-order fixtures, feed Oxfmt the HTML with the attributes
already in the order asserted by upstream. For named slots, use the common
`x-slot` tag key in the equivalent HTML and restore each source spelling
after formatting. For `@verbatim`, keep the raw region byte-for-byte and use
the indentation of a placeholder comment for the opening directive.

A sibling `<case>.mago.expected.blade` covers differences verified with the
Mago CLI (1.59.0). Some Oxfmt references also use Mago for the PHP portions.
Wrap each PHP fragment in one `if (true) { … }` per level of expected
indentation. Add one more level for `@php` bodies. Format Blade echoes as
parenthesized expression statements and directive argument lists as calls.
Remove the temporary wrappers and reattach the Blade or PHP delimiters.
Match the fixture's options and bladefmt's PHP settings, including
`array-table-style-alignment = false`.

For plain HTML Tailwind cases, use `sortTailwindcss: true`, or set
`sortTailwindcss.config` to the reference config named in the case. The
CommonJS config needs Tailwind CSS v3 to resolve `tailwindcss/defaultTheme`
(the verification used 3.4.19). Default sorting in Oxfmt 0.79.0 places
`container` after the `z-*` utilities in three of these fixtures. The
CommonJS and ES module cases with explicit configs retain the upstream
class order but collapse the empty element to one line. For class lists with
Blade, restore the complete expressions or conditional groups after checking
the HTML layout and class whitespace with Oxfmt.

## Blade preservation references

A `.bladefmt.expected.blade` sibling takes precedence over the independent
formatter references when restoring Blade requires different output for safety.
The original upstream and Oxfmt references remain unchanged. These references
retain Oxfmt's layout while preserving source delimiters in JavaScript literals
containing echoes (`cli/complicated_directive_in_script_tag`, `cli/large_file`,
and `options/use_tabs_inside_script_tag_if_usetabs_option_passed`), or choosing
an HTML attribute delimiter using its restored PHP value
(`cli/runtime_config_test_no_single_quote`).

`line_break/else_token_auto_line_breaking` is preserved because `Baz@endif`
contains a word-adjacent `@` that Laravel does not compile as a directive.
Moving it onto a new line would change the rendered template.
