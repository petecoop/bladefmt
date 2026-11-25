# bladefmt

A formatter for Laravel Blade templates. It uses [Oxc](https://oxc.rs/docs/guide/what-is-oxc.html) to format HTML, inline scripts, and styles, and [Mago](https://mago.carthage.software/latest/en/) to format supported PHP expressions and blocks.

Best used alongside [Oxfmt](https://oxc.rs/docs/guide/usage/formatter.html) and [Mago](https://mago.carthage.software/latest/en/)

## Usage

Run `bladefmt` to format `.blade.php` files in the current directory and its subdirectories. Pass files, directories, or quoted globs to narrow the selection. Files are updated in place by default.

```sh
bladefmt
bladefmt resources/views
bladefmt 'resources/**/*.blade.php' '!**/fixtures/*.blade.php'
bladefmt --check resources/views
bladefmt --stdin-filepath view.blade.php < view.blade.php
```

`--check` lists files that would change. `--stdin-filepath` writes formatted output to stdout.

File runs print a completion summary to stderr, for example
`Finished in 11ms on 8 files.` Bladefmt currently processes files
sequentially. Stdin formatting does not print a completion summary.

### VS Code

Install [Custom Local Formatters](https://marketplace.visualstudio.com/items?itemName=jkillian.custom-local-formatters)
and make sure `bladefmt` is on your `PATH`. Add this to your VS Code `settings.json`
(merge with any existing formatter settings):

```json
{
  "customLocalFormatters.formatters": [
    {
      "command": "bladefmt --stdin-filepath \"${file}\"",
      "languages": ["blade"],
      "patterns": ["**/*.blade.php"]
    }
  ],
  "[blade]": {
    "editor.defaultFormatter": "jkillian.custom-local-formatters",
    "editor.formatOnSave": true
  }
}
```

Open your templates in Blade language mode. They will format on save, or you can
run **Format Document** from the Command Palette.

## Configuration

For each template, bladefmt searches its parent directories for the nearest
`.oxfmtrc.json` or `.oxfmtrc.jsonc`. It applies matching `overrides` to the
template path and uses the resulting options for markup and embedded languages.
Use `--config PATH` to select the JSON or JSONC file explicitly.

For example, add an `.oxfmtrc.json` to your project root:

```json
{
  "printWidth": 100,
  "tabWidth": 2,
  "singleQuote": true,
  "wrapAttributes": "force-expand-multiline",
  "wrapAttributesMinAttrs": 3,
  "sortTailwindcssClasses": true
}
```

Shared options such as `printWidth` and `tabWidth` apply to markup and embedded
languages. `singleQuote` controls JavaScript and CSS quotes; PHP quoting is
configured separately.

### PHP

Bladefmt also searches for the nearest `mago.toml` and uses its `php-version`
and `[formatter]` settings for PHP fragments, including any formatter preset.
Line endings follow the template's Oxfmt settings throughout. The Blade options
`phpVersion`, `noSingleQuote`, and `noTrailingCommaPhp` in the selected JSON or
JSONC file take precedence for those PHP settings. The default target is PHP 8.4.

### Attributes

Set `wrapAttributes` to `force-expand-multiline` to place attributes on separate lines. `wrapAttributesMinAttrs` sets the minimum number of attributes that trigger wrapping and defaults to two.

### Alpine and Livewire

Bladefmt formats supported Alpine expressions and event handlers with Oxc.
On a Blade component, `:prop` binds PHP and `::prop` escapes that binding
for Alpine. Explicit Alpine attributes such as `x-data` and `x-on:click`
also work on components. Inside an `x-data` object, Bladefmt can format around
complete properties supplied by `@js(...)` or `@entangle(...)`, including
Livewire's `.live` modifier. Supported `x-for` headers have up to three simple
aliases. Other alias patterns retain their source formatting.

Livewire component bindings such as `:document` use the PHP formatter.
The contents of `:key` on a Livewire component and `wire:*` attributes
retain their source formatting. Alpine expressions such as `$wire.save()`
still use the JavaScript formatter.

### Tailwind CSS

Bladefmt sorts Tailwind classes by default. Set `sortTailwindcssClasses` to
`false` in the formatting config to preserve class order. Bladefmt looks for
a Tailwind config near the template or uses `tailwindcssConfigPath`, resolved
relative to the formatting config. It reads static `prefix` and
`theme.screens` settings from JSON, CommonJS, and ES module config objects.
Automatically discovered configs that cannot be read as static objects use
the default class order. The `tailwindcssConfig` option accepts the same
settings inline. The sorter keeps complete Blade expressions and conditional
groups together, including any class name assembled from an expression.


## Acknowledgements

Parts of the regression fixtures are adapted from
[shufo/blade-formatter 1.44.6](https://github.com/shufo/blade-formatter/tree/92098fbdc2dbaa139d1c3bccf2ef1d48b47de037/__tests__).
The suite includes modified upstream cases, expected outputs maintained for
bladefmt, and additional bladefmt regressions. The adapted material retains
its upstream copyright and [MIT license](tests/fixtures/blade_formatter/LICENSE).

## Rust library

Add bladefmt as a Git dependency. Put the allocator patch in your workspace
root's `Cargo.toml` so Oxc's formatters and external parsers use the same
allocator type.

```toml
[dependencies]
bladefmt = { git = "https://github.com/petecoop/bladefmt.git" }

[patch.crates-io]
oxc_allocator = { git = "https://github.com/oxc-project/oxc.git", tag = "oxfmt_v0.79.0" }
```

```rust
fn main() -> std::io::Result<()> {
    let output = bladefmt::format("<p>{{  $name }}</p>")?;
    assert_eq!(output, "<p>{{ $name }}</p>\n");
    Ok(())
}
```

`bladefmt::format` uses the built-in settings and preserves the original
string if the formatter skips the template. Use
`bladefmt::Formatter::from_path(template_path, None)` to load the same project
settings as the CLI. The path can refer to an unsaved buffer. Reuse the
formatter for inputs that share those settings, or call
`format_with_outcome` to get the reason a template was skipped.
`FormatResult::Skipped` contains a `SkipReason` with a `message` and an optional
one-based `line` in the original source. The CLI includes these details too:

```text
view.blade.php skipped (line 12: unclosed @if block; expected @endif)
```

For failures where a source location cannot be determined reliably, the message
omits the line number. Skipped templates are preserved unchanged.

## License

bladefmt is released under the [MIT License](LICENSE).
