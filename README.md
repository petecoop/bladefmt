# bladefmt

A formatter for Laravel Blade templates that combines other formatting tools: [Oxc](https://oxc.rs/docs/guide/what-is-oxc.html) & [Mago](https://mago.carthage.software/latest/en/) to handle the things they are best at.

**Features**
- Extremely fast Blade template formatting
- html, js, css are formatted by Oxfmt
- PHP is formatted by Mago
- Livewire & Alpine.js expression formatting
- Tailwind class sorting

## Usage

Run `bladefmt` to format all `.blade.php` files in the current directory and its subdirectories. Pass files, directories, or quoted globs to narrow the selection. Files are updated in place by default.

```sh
bladefmt
bladefmt resources/views
bladefmt 'resources/**/*.blade.php' '!**/fixtures/*.blade.php'
bladefmt --check resources/views
bladefmt --stdin-filepath view.blade.php < view.blade.php
```

`--check` lists files that would change without writing.

`--stdin-filepath` writes formatted output to stdout.

## Configuration

Bladefmt reads matching `.editorconfig` rules for each template. These are the defaults:

```ini
[*.blade.php]
indent_style = space
indent_size = 4
max_line_length = 100
end_of_line = lf
insert_final_newline = true
```

### PHP

Bladefmt reads nearest `mago.toml`.

```toml
php-version = "8.4"

[formatter]
single-quote = true
trailing-comma = true
```

See [Mago Configuration Reference](https://mago.carthage.software/1.61.0/en/tools/formatter/configuration-reference/) for a full list of values.

### JS

Bladefmt reads the nearest `.oxfmtrc.json` or `.oxfmtrc.jsonc` in the template's parent
directories.

```json
{
  "singleQuote": false,
  "semi": true,
  "trailingComma": "all",
}
```

See [Oxfmt Configuration Reference](https://oxc.rs/docs/guide/usage/formatter/config-file-reference.html) for a full list of values.

### Ignoring code from formatting

Ignore next line

```blade
{{-- bladefmt-ignore --}}
<td   align="right">{{ $total }}</td>
```

Ignore block:

```blade
{{-- bladefmt-ignore-start --}}
@if ($table)
    <td   align="right">{{ $total }}</td>
@endif
{{-- bladefmt-ignore-end --}}
```

Ignore the whole file:

```blade
{{-- bladefmt-ignore-file --}}
```

Also supported for compatibility: `oxfmt-ignore`, `prettier-ignore`, `prettier-ignore-start`/`-end`, and blade-formatter's `blade-formatter-disable-next-line`, `blade-formatter-disable`/`-enable`.

## VS Code Auto Formatting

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

## Acknowledgements

The test suite originates from [shufo/blade-formatter](https://github.com/shufo/blade-formatter)


## License

[MIT License](LICENSE).
