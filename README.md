# bladefmt

A Rust prototype that formats supported Blade templates in-process using
the Oxc HTML and embedded-language printers. Cargo pins the formatter
crates to Oxc's v0.79.0 formatter release. The resulting executable runs
standalone.

## Usage

Build with Rust 1.98 or newer. Cargo fetches the pinned Oxc source and its
dependencies on the first build. Run the binary from the project directory:

    cargo build --locked
    ./target/debug/bladefmt resources/views/demo.blade.php
    ./target/debug/bladefmt --check resources/views/demo.blade.php
    ./target/debug/bladefmt --write resources/views/demo.blade.php
    ./target/debug/bladefmt --stdin-filepath resources/views/demo.blade.php < resources/views/demo.blade.php

The CLI takes one file per invocation. Default output goes to stdout. Check
mode exits 1 for a supported file that would change. Usage and engine errors
exit 2. An unsupported template is reported on stderr and skipped successfully.

The CLI reads shared formatting options from the nearest .oxfmtrc.json or
.oxfmtrc.jsonc, or from an explicit --config path. It supports print width,
tabs and indentation, line endings, final newline, HTML whitespace sensitivity
and attribute layout, and common JavaScript options such as quotes, semicolons
and trailing commas. Config overrides, .editorconfig, ignore patterns,
import sorting, and Tailwind sorting are outside this prototype.

## First slice

- HTML-compatible templates go directly through Oxc's HTML formatter.
  Its shared formatting session dispatches embedded JavaScript, TypeScript,
  CSS, JSON, GraphQL, and HTML to their Oxc crates. Set
  embeddedLanguageFormatting to off to preserve embedded source.
- A single outer @if with optional @elseif and @else is supported when the
  directives occupy their own lines and each branch contains plain HTML.
  Independent HTML wrappers let Oxc choose layout at the proper nesting
  depth. The wrapper boundaries must round-trip before the result is used.
- The prototype skips templates with Blade echoes, Blade components, nested
  Blade directives, Blade syntax inside a script, or markup that crosses
  conditional branches. The token check can also skip ordinary text with
  Blade-like syntax, such as CSS at-rules. PHP directive arguments are preserved.

## Verification

    cargo test --locked

The integration tests exercise the executable without PATH. They check HTML
and embedded-language output, nested layout, and idempotence. Cases are
adapted from the inline-script, conditional, component-attribute, and
unbalanced-markup scenarios in
[Shufo's formatter suite](https://github.com/shufo/blade-formatter/tree/92098fbdc2dbaa139d1c3bccf2ef1d48b47de037/__tests__/formatter).
