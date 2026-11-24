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

Thanks to [shufo/blade-formatter](https://github.com/shufo/blade-formatter) for
its work on Blade formatting and the reference fixtures used by bladefmt's
regression suite. The imported fixtures retain their upstream MIT license.

## License

bladefmt is released under the [MIT License](LICENSE).
