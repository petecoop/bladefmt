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

Set `sortTailwindcssClasses` to sort static Tailwind classes. bladefmt looks
for a Tailwind config near the template or uses the explicit
`tailwindcssConfigPath`, resolved relative to the bladefmt config. It reads
static `prefix` and `theme.screens` settings from JSON, CommonJS, and ES
module config objects. The `tailwindcssConfig` option accepts the same
settings inline. The sorter keeps complete Blade expressions and conditional
groups together, including any class name assembled from an expression.

The [upstream fixture suite](tests/fixtures/blade_formatter/README.md) runs
with `cargo test`. Run `cargo test --test blade_formatter` for the template
fixtures and their idempotence checks.
