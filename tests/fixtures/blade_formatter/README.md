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

## Independently verified Oxfmt output

A sibling `<case>.oxfmt.expected.blade` takes precedence when the pinned
Oxfmt CLI (0.79.0) verifies a difference in shared formatting, such as
CSS spacing, HTML line wrapping, or class order. The original
upstream bytes remain in `<case>.expected.blade`. The harness still requires
a bladefmt mapping for every upstream option the case uses.

For plain HTML, feed the input to Oxfmt with `--stdin-filepath input.html`
and the same line width, indentation, and line ending settings the harness
uses. The four loop cases and `styles/css_at_rule_issue_430` use a plain
`<div>` wrapper in place of the opening and closing Blade directives.
Format the wrapped body and reattach the upstream directive lines to retain
their placement and PHP formatting.

For plain HTML Tailwind cases, use `sortTailwindcss: true`, or set
`sortTailwindcss.config` to the reference config named in the case. The
CommonJS config needs Tailwind CSS v3 to resolve `tailwindcss/defaultTheme`
(the verification used 3.4.19). Default sorting in Oxfmt 0.79.0 places
`container` after the `z-*` utilities in three of these fixtures. The
CommonJS and ES module cases with explicit configs retain the upstream
class order but collapse the empty element to one line. Bladefmt still
requires a standalone Tailwind sorting implementation to pass those
sorting tests. Blade-containing class lists keep their upstream
expectations.
