# bladefmt

A standalone formatter for Laravel Blade templates built on [Oxc](https://oxc.rs/). It uses Oxc to format HTML, inline scripts, and styles.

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
