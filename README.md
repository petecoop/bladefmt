# bladefmt

A standalone formatter for Laravel Blade templates. It uses Oxc to format HTML, inline scripts, and styles, and Mago to format supported PHP expressions and blocks.

## Usage

Run `bladefmt` to format `.blade.php` files in the current directory and its subdirectories. Pass files, directories, or quoted globs to narrow the selection. Files are updated in place by default.

```sh
bladefmt
bladefmt resources/views
bladefmt 'resources/**/*.blade.php' '!**/fixtures/*.blade.php'
bladefmt --check resources/views
bladefmt --stdin-filepath view.blade.php < view.blade.php
```

`--check` lists files that would change. `--stdin-filepath` writes formatted output to stdout. Use `--config PATH` to select a formatting config.

Set `phpVersion` to target a specific PHP release. The default is PHP 8.4. Set `noSingleQuote` or `noTrailingCommaPhp` to adjust PHP string quotes or trailing commas.

Set `wrapAttributes` to `force-expand-multiline` to place attributes on separate lines. `wrapAttributesMinAttrs` sets the minimum number of attributes that trigger wrapping and defaults to two.
