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
cargo test --test blade_formatter -- --ignored
cargo test --test blade_formatter builtin_directives::forelse -- --ignored
cargo test --test blade_formatter -- --list
```

These tests are ignored by default because Blade support is still in progress and
Oxc layout can differ from the reference. Each test compares bladefmt's stdout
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
