# bladefmt

A formatter for Laravel Blade templates that combines other formatting tools: [Oxc](https://oxc.rs/docs/guide/what-is-oxc.html) & [Mago](https://mago.carthage.software/latest/en/) to handle the things they are best at.

**Features**
- Extremely fast Blade template formatting (over 50x faster than other Blade formatters, using about a tenth of the memory, [see benchmarks](#benchmarks))
- html, js, css are formatted by Oxfmt
- PHP is formatted by Mago
- Livewire & Alpine.js expression formatting
- Tailwind class sorting
- Formatting failures have nice error messages and works well as a basic linter for blade

## Installation

macOS and Linux:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/petecoop/bladefmt/releases/latest/download/bladefmt-installer.sh | sh
```

Windows:

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/petecoop/bladefmt/releases/latest/download/bladefmt-installer.ps1 | iex"
```

The installer places `bladefmt` in `~/.local/bin`. Update to the latest release, or a
specific one, with:

```sh
bladefmt self-update
bladefmt self-update 1.0.0
```

Prebuilt archives for each platform are attached to every
[GitHub release](https://github.com/petecoop/bladefmt/releases). To build from source:

```sh
cargo install --locked --git https://github.com/petecoop/bladefmt --tag v1.0.0
```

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

## Benchmarks

Checking the formatting of 436 Blade templates (1.9 MB) from [Coolify](https://github.com/coollabsio/coolify), [Relaticle](https://github.com/Relaticle/relaticle) and [Laravel Pulse](https://github.com/laravel/pulse) on an Apple M3 Max with 14 cores. Every tool runs in check mode, so each one formats every template without writing any files.

| Tool | Time | Peak memory |
|:--|--:|--:|
| bladefmt (14 threads) | 35 ms | 36 MB |
| bladefmt (1 thread) | 191 ms (×5.5) | 22 MB (×0.6) |
| [prettier-plugin-laravel-blade](https://www.npmjs.com/package/prettier-plugin-laravel-blade) 1.6.0 | 1.87 s (×54) | 378 MB (×10.5) |
| [prettier-plugin-blade](https://www.npmjs.com/package/prettier-plugin-blade) 3.3.3 | 2.34 s (×67) | 356 MB (×9.9) |
| [@shufo/prettier-plugin-blade](https://github.com/shufo/prettier-plugin-blade) 1.16.3 | 6.38 s (×184) | 532 MB (×15) |

## Acknowledgements

The test suite originates from [shufo/blade-formatter](https://github.com/shufo/blade-formatter)

## License

[MIT License](LICENSE). Licenses for bundled dependencies are listed in
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
