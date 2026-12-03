# wcc - Workflow Clipboard Commander

A collection of command-line tools for clipboard operations, code analysis, and development workflow automation.

## Tools Overview

| Tool | Purpose | Description |
|------|---------|-------------|
| `wcn` | Copy to clipboard | Copy file content, functions, or specific lines to clipboard |
| `wcp` | Paste from clipboard | Write clipboard content to files with backup and diff |
| `wcf` | Function replacement | Replace function implementations across Rust files |
| `wcl` | List/Analyze | Analyze directories and copy file contents |
| `wcc` | Command wrapper | Run commands and capture stdout/stderr to clipboard |
| `wcz` | Zip folders | Archive one or more folders with configurable ignore rules |

## Installation

```bash
cargo install --path .

# Or build specific binaries:
cargo build --release --bin wcn
cargo build --release --bin wcp
cargo build --release --bin wcf
cargo build --release --bin wcl
cargo build --release --bin wcc
cargo build --release --bin wcz
```

## Configuration
All tools use a unified configuration file at ~/.config/wcc/config.toml:

```toml
[wcc]
history_dir = "/home/user/.local/state/wcc/history"
compress_above_bytes = 16384
time_format = "%H:%M:%S %d.%m.%Y"
default_cargo_mode = "debug"
# Multiline editor shortcuts (change these to avoid Zellij key conflicts)
editor_run_key = "Ctrl+Enter"
editor_run_alt_key = "F6"
editor_history_prev_key = "F7"
editor_history_next_key = "F8"
editor_undo_key = "Ctrl+Z"
editor_redo_key = "Ctrl+Shift+Z"
editor_redo_alt_key = "Alt+U" # fallback when terminal/Zellij loses Ctrl+Shift modifier
editor_word_left_key = "Ctrl+Left"
editor_word_right_key = "Ctrl+Right"
editor_delete_word_backward_key = "Ctrl+Backspace"
editor_delete_word_forward_key = "Ctrl+Delete"
editor_syntax_highlighting = true
# Opt-in: lock Zellij hotkeys while the no-argument editor is open
editor_zellij_lock = false

[wcl]
max_file_size_kb = 50
max_file_words_to_copy = 10000
skip_patterns = [".o", ".pyc", ".exe", ".bkp"]
skip_dirs = ["target", "node_modules", ".git"]
show_function_details = true
parallel_processing = true
max_threads = 8

[wcn]
show_time_in_header = true

[wcp]
auto_backup = true
backup_suffix = ".bkp"

[wcf]
auto_format = true
backup_before_replace = true

[wcz]
default_folder = "~/mg/zips/"
ignore = ["target", ".git", "*.bkp"]
ignore_regexes = []
```


## Tool Details
### wcn - Copy to Clipboard
Copy file content to clipboard, with optional filtering and function extraction.

```bash
# Copy entire file
wcn src/main.rs

# Copy first/last N lines
wcn -h 10 src/main.rs      # first 10 lines
wcn -t 20 src/main.rs      # last 20 lines
wcn -h 10 -t 10 file.rs    # show head and tail

# Extract specific function
wcn -f main src/main.rs

# Interactive file selection with fzf
wcn

# With flags
wcn -h 30 -f parse_args src/main.rs
```

### Options:

- -h, --head N - Copy first N lines

- -t, --tail N - Copy last N lines

- -f, --function NAME - Extract a specific function

### Features:

- Adds comment header with filename and timestamp

- Respects language-specific comment syntax

- Shows colored statistics

## wcp - Paste from Clipboard
Write clipboard content to files with automatic backups and diff visualization.

```bash
# Write to specific file
wcp output.txt

# Write to path (creates directories if needed)
wcp src/new_file.rs

# Interactive with fzf
wcp
```

### Features:

- Creates backup (file.bkp) before overwriting

- Shows colored diff between old and new content

- Per-function diff statistics

- Creates parent directories automatically

- fzf file picker for interactive selection

## wcf - Function Replacement
Replace function implementations across Rust files using clipboard content.

```bash
# Replace in entire directory
wcf src/

# Replace in specific file
wcf src/main.rs

# Interactive mode with fzf selection
wcf
```

### Features:

- Multi-function clipboard parsing

- Preserves function signatures (pub, async, etc.)

- Runs rustfmt after replacement

- Creates backups before modifications

- Interactive confirmation per function

- Colored diff preview

- Accumulates all changes to clipboard

## wcl - Directory Analyzer
Analyze directories and copy file contents to clipboard.

```bash
# Analyze current directory
wcl

# Analyze specific path
wcl /path/to/project
```

### Output:

- Summary statistics (files, lines, words, chars, bytes)

- Per-file breakdown with function/class detection

- Function/class details with line numbers

- Usage statistics (optional)

- Full file contents for small files (configurable)

- Configuration:

- max_file_words_to_copy - Maximum words to include (default: 10000)

- skip_patterns - File extensions to skip

- skip_dirs - Directories to skip

- parallel_processing - Enable multi-threading

## wcc - Command Wrapper
Run commands and capture stdout/stderr to clipboard.

```bash
# Run command and capture output
wcc -- cargo build
wcc -- ls -la

# Build wrapper (cargo build)
wcc build
wcc build --release

# Run wrapper (cargo run)
wcc run
wcc run --release

# Configure default mode
wcc config --show
wcc config --set-cargo-mode release
```

### Plain clipboard payload on stdout (`-o` / `--output`)

Use `-o` to write the **exact plain-text clipboard payload** to stdout instead of
copying it. Normal command output and colored status messages are suppressed in
this mode; the command's stdout, stderr and exit code are embedded in the payload.
The flag applies to normal commands, the multiline editor, and Cargo wrappers.
Failures still return a nonzero exit status. Regular mode is unchanged.

```bash
wcc -o 'echo hello' > command-result.txt
wcc -o 'echo hello | wc -c' | cat
wcc -o build --release > build-result.txt
wcc -o run > run-result.txt
wcc -o               # interactive: editor uses /dev/tty, stdout stays clean
```

The payload format is `$ command # timestamp`, `[stdout]`, `[stderr]`,
`[exit code]`. No ANSI color codes, live output, or additional status text
is written to stdout. Clipboard contents are not replaced when `-o` is used.

### Interactive multiline commands

Running `wcc` without arguments opens a built-in Ratatui script editor. You can
paste or type complete Bash scripts, including newlines, loops, redirects,
`&&`, `||`, and pipelines. The editor restores your terminal before execution;
command output is shown normally and copied to the clipboard with the script,
stdout, stderr, and exit code.

- **Enter** inserts a newline; run/history keys are configurable under `[wcc]`.
  Defaults: **Ctrl+S** or **F5** to run, **Alt+Up / Alt+Down** for history.
  To avoid Zellij bindings use **Ctrl+Enter** (if supported by your terminal) or **F6**
  to run, **F7 / F8** for history as in the example above.
- Set any binding to `"none"` to disable it (e.g. `editor_run_key = "none"`).
- Supported keys: `Ctrl+...`, `Alt+...`, `Shift+...`, combinations, `F1`–`F24`,
  `Enter`, `Up`, `Down`, `Left`, `Right`, `Tab`, `Esc`, `Home`, `End`, `Delete`,
  `Backspace`, `Insert`, `Space`, and single character keys.
- **Ctrl+Z** undo, **Ctrl+Shift+Z** redo; **Ctrl+Left / Ctrl+Right** move by word;
  **Ctrl+Backspace / Ctrl+Delete** delete a word backward/forward. All six
  shortcuts can be overridden or set to `"none"` under `[wcc]`. Undo stores
  up to 500 editing actions; paste and word deletion are single undo actions.
- Terminal and Zellij must forward the configured key events to wcc. In terminals
  that do not distinguish Ctrl+Shift+Z, choose an alternative such as `Alt+U`.
- **Esc** / **Ctrl+C** cancel (these safety keys are fixed).
- Bash syntax highlighting is enabled by default, and can be disabled using
  `editor_syntax_highlighting = false`. Highlighting is lexical, not full shell parsing.
- **Arrow keys, Home, End, Backspace, Delete** edit text; bracketed paste is supported.
- Scripts run in `bash -o pipefail -c` (falling back to `sh -c` if Bash is absent).
  With Bash, errors in earlier pipeline stages are reflected in the final exit code.

Example of an interactive script:

```bash
set -e
cargo build --release 2>&1 | tee /tmp/wcc-build.log
rg 'warning:|error:' /tmp/wcc-build.log || true
```

Non-interactive use is supported as well:

```bash
printf 'echo first\nprintf "hello\n" | wc -l\n' | wcc -
wcc 'printf "hello\n" | wc -l'
```

### Features:

- Captures both stdout and stderr

- Preserves colors in terminal, strips for clipboard

- Saves command history with timestamps

- Configurable default build mode

- Shows diff statistics for changes

## wcz - Zip Folders
Archive the contents of one or more folders. For a single folder, its contents are placed at the archive root; with multiple folders each input gets its own top-level folder.

```bash
# Uses [wcz].default_folder when configured
wcz ./project

# Multiple folders
wcz ./src ./tests

# Override destination directory
wcz -o ./zips ./project

# Explicit archive path
wcz -o ./backup.zip ./project

# Override archive filename while keeping configured/default destination
wcz -n source-snapshot ./project

# Add one-off ignores on top of config
wcz --ignore target --ignore '*.log' ./project

# Short form; comma-separated values are also accepted
wcz -i 'target,.git,*.tmp' ./project

# Add one-off regex ignores on top of config regexes
wcz --ignore-regex '^generated/' --ignore-regex '\\.cache$' ./project
```

Configuration lives in the same unified file as the other tools: `~/.config/wcc/config.toml`. `ignore` accepts literal names and `*`/`?` glob-style rules. `ignore_regexes` are matched against normalized relative paths. CLI `--ignore`/`-i` and `--ignore-regex` values are additive: they are appended to the configured rules for that invocation only. Both flags are repeatable and also accept comma-separated values. If `default_folder` is absent from an existing config and `--output` is not supplied, `wcz` writes to the current directory.

## Shared Features
### Colored Output
- All tools support beautiful colored output with:

- Heatmap colors for statistics (based on magnitude)

- Syntax highlighting for diffs

- Color-coded file names and function names

### fzf Integration
Tools like `wcn`, `wcp`, and `wcf` support fzf for interactive file selection:

### File preview with bat or head

- Typing new paths supported

- Auto-completion of existing files

### Clipboard Integration
All tools automatically copy relevant content to clipboard:

- `wcn` -> File content

- `wcp` -> Diff summary

- `wcf` -> Function replacement diff

- `wcl` -> Analysis report + file contents

- `wcc` -> Command output

### Unified Configuration
Single config file for all tools with sensible defaults and sections for each tool.

## Examples
### Copy function and replace in another file
```bash
# Copy function from source
wcn -f process_data src/module.rs

# Replace in target file
wcf src/target.rs
```

### Analyze project and copy for documentation

```bash
# Analyze and copy all small files
wcl src/

# Clipboard now contains:
# - Analysis report
# - All file contents (under 10000 words)
```

### Backup before editing
```bash
# wcp automatically creates .bkp files
wcp config.toml

# Edit file
vim config.toml

# Restore if needed
cp config.toml.bkp config.toml
```

## Development
### Building
```bash
# Build all
cargo build --release

# Build specific tool
cargo build --release --bin wcn
```

## Adding New Features
The tools share common modules:

- `common.rs` - Shared utilities (clipboard, colors, stats)

- `lib.rs` - Unified configuration handling

## Dependencies
### Essential:

- anyhow - Error handling

- arboard - Clipboard operations

- regex - Pattern matching

- similar - Diff generation

- serde - Configuration serialization

### Optional:

- `rayon` - Parallel processing (wcl)

- `crossterm` - Terminal colors

- `fzf` - Interactive file selection (external)

## License
MIT

## Nix development shells

`nix develop` does **not** include Nix-provided `cargo` or `rustc`, so
entering the default shell will not fetch the large Rust compiler. It uses
whatever Rust toolchain is already on your `PATH` (e.g. rustup's
`~/.cargo/bin`). Verify with `command -v cargo && rustc --version`.

If Rust is not installed, run `nix develop .#nix-rust` to explicitly use
Nix-provided Cargo and rustc. `nix build` still uses Nix-managed Rust and
may download the compiler.

### Multiline editor history (F7/F8 example)

`wcc` saves submitted commands, including multiline Bash scripts, as JSON lines in
`~/.config/wcc/history` (or `$XDG_CONFIG_HOME/wcc/history`). They are now
recalled newest-first; the first history-previous keypress loads the latest
command. The footer shows the history count and a status message. Executing an
empty editor no longer closes it.

To configure Zellij-friendly bindings in the existing `[wcc]` section of
`~/.config/wcc/config.toml`:

```toml
editor_run_key = "F6"
editor_run_alt_key = "none"
editor_history_prev_key = "F7"
editor_history_next_key = "F8"
editor_syntax_highlighting = true
```

If history count is zero after a successful command, inspect the writable
`~/.config/wcc/history` file and `$XDG_CONFIG_HOME`.

### Temporarily disable Zellij shortcuts inside `wcc`

In `~/.config/wcc/config.toml`, **add this setting to the existing `[wcc]` section**:

```toml
editor_zellij_lock = true
```

By default this is **false**. When enabled, interactive `wcc` (without
arguments) checks the `ZELLIJ` environment variable and calls
`zellij action switch-mode locked` before opening its Ratatui editor.
This is functionally equivalent to Zellij's default **Ctrl+G** lock binding,
but avoids injecting terminal keystrokes. On Ctrl+C, Esc, the configured
`editor_run_key` / `editor_run_alt_key`, or an ordinary editor error, the
editor is closed and `zellij action switch-mode normal` is invoked before
the submitted command runs. An empty submission keeps the editor open and
Zellij locked. Outside Zellij, the setting has no effect.

The Zellij CLI must be available on PATH. Only successful locks are undone;
failed locks show a warning and the editor continues unlocked.
Zellij's `switch-mode` affects all clients attached to the current session,
not just this pane. A force kill (`SIGKILL`) or power loss cannot run cleanup;
if stuck in locked mode use **Ctrl+G** to manually unlock. This assumes the
standard Zellij locked/normal modes and the default Ctrl+G unlock binding.

### Redo and terminal key encoding

The editor requests Kitty keyboard enhancement (`DISAMBIGUATE_ESCAPE_CODES`)
so compatible terminals/Zellij can distinguish `Ctrl+Shift+Z` from `Ctrl+Z`.
If the terminal still emits identical events, the application cannot distinguish
them. Use `Alt+U` to redo (configured via `editor_redo_alt_key`), or override
`editor_redo_key = "Alt+U"` and `editor_redo_alt_key = "none"`.

## Interactive Bash / PostgreSQL SQL editor

Run `wcc` without arguments. The interactive editor starts in **Bash** mode.
Press **F2** to switch between Bash and **PSQL** (the shortcut can be changed).
In PSQL mode, **Tab** cycles between the SQL editor, **User**, and **Database** fields;
enter PostgreSQL queries in the SQL panel and use your existing editor run key
(default `Ctrl+S`, alternate `F5`; `F6` if configured) to execute.

PSQL mode runs the equivalent of:

```bash
psql -X -w -v ON_ERROR_STOP=1 -U postgres -d postgres -f -
```

SQL is supplied to `psql` on stdin (not interpolated into shell command text).
Captured SQL results go into the usual `[stdout]`, `[stderr]`, `[exit code]`
clipboard payload; `wcc -o` prints that payload instead. PostgreSQL errors
produce a nonzero exit code. Bash history and SQL history are kept separately;
the SQL history is stored at `~/.config/wcc/sql_history`.

Add the following to the **existing** `[wcc]` section in
`~/.config/wcc/config.toml` to override connection defaults or the mode key:

```toml
editor_mode_key = "F2"
editor_psql_user = "postgres"
editor_psql_database = "postgres"
```

The `psql` client must be in PATH and access to PostgreSQL must already be
configured (for example via local peer/trust authentication, `.pgpass`, or
`PGPASSWORD`). The `-w` flag prevents an inaccessible password prompt from
hanging the editor; on missing credentials the error appears under `[stderr]`.

The existing Bash-only command-line and stdin modes are unchanged.

### Remembering the last PSQL connection

In the interactive editor, the last nonempty PostgreSQL **user** and **database** are
remembered across launches (including when you cancel with Ctrl+C / Esc).
They are saved in `$XDG_CONFIG_HOME/wcc/psql_connection.json` (normally
`~/.config/wcc/psql_connection.json`). The saved values take precedence over
`editor_psql_user` and `editor_psql_database` in `[wcc]`; those settings remain
initial defaults if no saved selection is available. To reset the selection,
delete `psql_connection.json`. Passwords are **never** saved by wcc; use
standard PostgreSQL authentication such as `.pgpass`.


## Execute Bash or SQL piped into `wcc`

Use `-t` / `--type` to specify which interpreter receives stdin:

```bash
printf 'echo hello\nprintf "second line\n"\n' | wcc -t bash
cat script.sh | wcc --type bash -o > result.txt
printf 'SELECT current_database();\n' | wcc -t sql
cat query.sql | wcc -t sql -o > result.txt
```

`-t sql` (alias `-t psql`) runs the supplied SQL using `psql -X -w -v ON_ERROR_STOP=1 -U <user> -d <database> -f -`. It uses the last user/database selected in the interactive editor from `~/.config/wcc/psql_connection.json`, falling back to `[wcc] editor_psql_user` and `editor_psql_database`. To override and remember a new connection:

```bash
cat query.sql | wcc -t sql -U postgres -d token_cache
cat query.sql | wcc -t sql -o              # reuses saved values
```

Password authentication is handled by libpq (such as `~/.pgpass`), not stored by `wcc`. `-o` writes the full ANSI-stripped clipboard-format payload to stdout instead of touching the clipboard; command output/status chatter is suppressed on stdout. Without `-o`, the usual clipboard mode is used. SQL errors are reflected in the exit status. For a literal inline source, use `wcc -t bash 'echo hello'` or `wcc -t sql 'SELECT 1;'`. An explicit `-t` without inline text requires piped/redirected stdin; without `-t`, existing interactive/editor behavior is unchanged.

### Ctrl+C while running an interactive command

After submitting a Bash or PSQL script in `wcc` (no arguments), pressing Ctrl+C now
interrupts the spawned process group, waits for shutdown output to finish, and
records all remaining stdout/stderr in the clipboard payload (or stdout with `-o`).
The reported exit code is `130` for user interruption, even if a Bash trap exits
with status 0. Processes that ignore Ctrl+C are force-terminated after a 3-second
grace period to avoid leaving `wcc` hanging. This does **not** change Ctrl+C
behavior **inside** the editor: it still cancels editing.

### Included-entry size histogram

After creating an archive, `wcz` prints a size-sorted report of every included file and folder. Entries are ordered ascending by uncompressed source size, so the largest ones appear last. Each folder's size is the cumulative size of its included descendant files (ignored files are excluded); folder rows are informational and overlap their descendant file rows. Unicode histogram bars are scaled to the largest reported entry. The final archive summary still reports the compressed ZIP size.


## Streaming command output (`--stream`)

The original `-o` mode still prints the *final formatted clipboard report* once the
command exits. Use the new `--stream` switch when downstream tools need to
consume stdout/stderr as they arrive. No `wcc` status banners or duplicate final
report are written to the streams in streaming mode.

```bash
# Live stdout/stderr, with the final formatted report saved to clipboard
wcc --stream -- cargo build --release

# Clean wrapper: live stdout and stderr, no clipboard changes or report footer
wcc -o --stream -- cargo build --release

# Stream Bash or SQL source from stdin (the input is source code, not process stdin)
printf 'echo hello\n' | wcc -t bash -o --stream
printf 'SELECT 1;\n' | wcc -t sql -o --stream

# Preserve both streams when redirecting
wcc -o --stream -- cargo build >build.stdout 2>build.stderr
```

`--stream` alone forwards live output and copies a completed report to clipboard.
`-o --stream` forwards live output only (stdout to stdout, stderr to stderr),
strips ANSI escapes, and does not touch clipboard. The wrapped command's exit
status is propagated. Ctrl+C is forwarded to the command group and output is
drained until its pipes close.

The reader forwards chunks as soon as the child flushes, even if they do not
contain a newline; incomplete UTF-8 characters are reassembled across chunks.
Programs that buffer their own stdout still control when data becomes available.
`wcc -- cmd` uses pipes rather than a PTY, so full-screen terminal programs
may behave differently.
