use std::{
    collections::HashSet,
    fs,
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use arboard::Clipboard;
use clap::{Parser, Subcommand, ValueEnum};
use crossterm::{
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, PushKeyboardEnhancementFlags, PopKeyboardEnhancementFlags},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Terminal,
};
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::flag;
use thiserror::Error;
use wcc::config::init_config;
use wcc::load_unified_config;

#[derive(Parser, Debug)]
#[command(author, version, about = "Run commands and copy output to clipboard")]
struct Cli {
    /// Print the clipboard payload to stdout as plain text instead of copying it.
    #[arg(short = 'o', long = "output", global = true)]
    output: bool,

    /// Forward stdout/stderr as they arrive. With -o, emit only the live streams;
    /// without -o, also copy the final formatted report to the clipboard.
    #[arg(long = "stream", global = true)]
    stream: bool,

    /// Interpret piped stdin or the supplied source as Bash or PostgreSQL SQL.
    #[arg(short = 't', long = "type", value_enum, global = true)]
    source_type: Option<SourceType>,

    /// PostgreSQL role (SQL mode only); saved for subsequent invocations.
    #[arg(short = 'U', long = "user", global = true)]
    pg_user: Option<String>,

    /// PostgreSQL database (SQL mode only); saved for subsequent invocations.
    #[arg(short = 'd', long = "database", global = true)]
    pg_database: Option<String>,

    #[command(subcommand)]
    command: Option<Mode>,

    #[arg(trailing_var_arg = true)]
    cmd: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SourceType {
    Bash,
    #[value(alias = "psql")]
    Sql,
}

#[derive(Subcommand, Debug)]
enum Mode {
    /// Build a package (wraps cargo build)
    Build {
        #[arg(short, long)]
        release: bool,
        #[arg(long)]
        debug: bool,
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },

    /// Run a binary (wraps cargo run)
    Run {
        #[arg(short, long)]
        release: bool,
        #[arg(long)]
        debug: bool,
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },

    /// Configure wcc settings
    Config {
        #[arg(long)]
        set_cargo_mode: Option<String>,
        #[arg(long)]
        show: bool,
        #[arg(long)]
        init: bool,
    },
}

#[derive(Error, Debug)]
enum WccError {
    #[error("no command specified")]
    NoCommand,
}

#[derive(Debug)]
struct StreamTail {
    content: String,
}

impl StreamTail {
    fn new() -> Self {
        Self {
            content: String::new(),
        }
    }

    fn push(&mut self, chunk: &str) {
        self.content.push_str(chunk);
    }
}

#[derive(Debug)]
enum Msg {
    Stdout(String),
    Stderr(String),
}

fn format_clipboard_payload(command: &[String], stdout: &str, stderr: &str, exit_code: Option<i32>) -> String {
    use chrono::Local;
    let timestamp = Local::now().format("%H:%M:%S %d.%m.%Y");
    format!(
        "$ {} # {}\n\n[stdout]\n{}\n\n[stderr]\n{}\n\n[exit code]\n{}",
        command.join(" "),
        timestamp,
        strip_ansi_codes(stdout),
        strip_ansi_codes(stderr),
        exit_code.map(|code| code.to_string()).unwrap_or_else(|| "terminated by signal".to_string())
    )
}

fn emit_output(command: &[String], stdout: &str, stderr: &str, exit_code: Option<i32>, output: bool) -> Result<()> {
    let payload = format_clipboard_payload(command, stdout, stderr, exit_code);
    if output {
        let mut stdout = io::stdout().lock();
        stdout.write_all(payload.as_bytes())?;
        stdout.flush()?;
        return Ok(());
    }
    set_clipboard_text(&payload)
}

// Raw live streams retain their original file descriptors. In -o --stream mode,
// remove ANSI styling, as -o promises plain output. Do not append the final
// formatted clipboard report to stdout: that would corrupt pipelines.
fn forward_live(data: &str, is_stderr: bool, output: bool) -> Result<()> {
    let rendered = if output { strip_ansi_codes(data) } else { data.to_string() };
    if is_stderr {
        let mut writer = io::stderr().lock();
        writer.write_all(rendered.as_bytes())?;
        writer.flush()?;
    } else {
        let mut writer = io::stdout().lock();
        writer.write_all(rendered.as_bytes())?;
        writer.flush()?;
    }
    Ok(())
}

fn emit_selected_output(command: &[String], stdout: &str, stderr: &str, code: Option<i32>, output: bool, stream: bool) -> Result<()> {
    if stream && output { return Ok(()); }
    emit_output(command, stdout, stderr, code, output)
}

fn set_clipboard_text(payload: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let mut child = Command::new("wl-copy")
                .arg("--type")
                .arg("text/plain;charset=utf-8")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn wl-copy")?;
            {
                let mut stdin = child.stdin.take().context("failed to open wl-copy stdin")?;
                stdin.write_all(payload.as_bytes())?;
                stdin.flush()?;
            }
            let _ = child.wait();
            return Ok(());
        }
    }
    let mut cb = Clipboard::new().context("clipboard init failed")?;
    cb.set_text(payload.to_owned())?;
    Ok(())
}

fn spawn_reader<R: io::Read + Send + 'static>(mut reader: R, tx: Sender<Msg>, is_err: bool) {
    // Stream bytes as soon as the producer flushes, not only after a newline.
    // Retain incomplete UTF-8 sequences between reads so chunk boundaries
    // do not corrupt Unicode characters in captured output.
    thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        let mut pending = Vec::<u8>::new();
        let send = |text: String| {
            if !text.is_empty() {
                let _ = tx.send(if is_err { Msg::Stderr(text) } else { Msg::Stdout(text) });
            }
        };
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    pending.extend_from_slice(&buffer[..n]);
                    loop {
                        match std::str::from_utf8(&pending) {
                            Ok(text) => {
                                send(text.to_owned());
                                pending.clear();
                                break;
                            }
                            Err(e) => {
                                let valid = e.valid_up_to();
                                if valid > 0 {
                                    send(String::from_utf8_lossy(&pending[..valid]).into_owned());
                                    pending.drain(..valid);
                                }
                                if let Some(len) = e.error_len() {
                                    send("�".to_owned());
                                    pending.drain(..len);
                                } else {
                                    // Remaining bytes are a valid but incomplete UTF-8 prefix.
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if !pending.is_empty() { send(String::from_utf8_lossy(&pending).into_owned()); }
    });
}

fn spawn_stdin_forwarder(mut child_stdin: ChildStdin) {
    thread::spawn(move || {
        let mut input = io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if child_stdin.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    if child_stdin.flush().is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
}

// Run a child in a separate process group so Ctrl+C can be forwarded without
// interrupting wcc before its output has been collected and published.
#[cfg(unix)]
fn isolate_command_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn isolate_command_group(_command: &mut Command) {}

#[cfg(unix)]
fn signal_command_group(pid: u32, signal: i32) {
    // Negative PID addresses the process group created by process_group(0).
    unsafe extern "C" { fn kill(pid: i32, sig: i32) -> i32; }
    if let Ok(pid) = i32::try_from(pid) {
        unsafe { let _ = kill(-pid, signal); }
    }
}

#[cfg(not(unix))]
fn signal_command_group(_pid: u32, _signal: i32) {}

// Register SIGINT and SIGTERM while collecting the output. Unlike a blocking
// `rx.recv()` loop, this periodically checks for interrupts. On Ctrl+C we
// interrupt the entire child process group, then drain BOTH pipes until EOF,
// including output emitted by traps/shutdown handlers. An escalation prevents
// a command that ignores SIGINT from hanging wcc forever.
fn capture_interruptible_child(mut child: Child, output: bool, stream: bool) -> Result<(String, String, ExitStatus, bool)> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let int_handler = flag::register(SIGINT, Arc::clone(&interrupted))?;
    let term_handler = flag::register(SIGTERM, Arc::clone(&interrupted))?;
    let result = (|| -> Result<_> {
        let stdout = child.stdout.take().context("missing child stdout")?;
        let stderr = child.stderr.take().context("missing child stderr")?;
        let (tx, rx) = mpsc::channel();
        spawn_reader(stdout, tx.clone(), false);
        spawn_reader(stderr, tx, true);

        let mut out = String::new();
        let mut err = String::new();
        let mut sent_interrupt = false;
        let mut forced_termination = false;
        let mut interruption_at = None;
        let mut status = None;
        let mut streams_closed = false;

        loop {
            if interrupted.load(Ordering::Relaxed) && !sent_interrupt {
                sent_interrupt = true;
                interruption_at = Some(Instant::now());
                #[cfg(unix)]
                signal_command_group(child.id(), SIGINT);
                #[cfg(not(unix))]
                { let _ = child.kill(); }
            }
            if sent_interrupt && !forced_termination
                && interruption_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(3))
            {
                forced_termination = true;
                #[cfg(unix)]
                signal_command_group(child.id(), signal_hook::consts::signal::SIGKILL);
                let _ = child.kill();
            }

            match rx.recv_timeout(Duration::from_millis(30)) {
                Ok(Msg::Stdout(data)) => {
                    out.push_str(&data);
                    if !output || stream { forward_live(&data, false, output)?; }
                }
                Ok(Msg::Stderr(data)) => {
                    err.push_str(&data);
                    if !output || stream { forward_live(&data, true, output)?; }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => streams_closed = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if status.is_none() { status = child.try_wait()?; }
            if streams_closed && status.is_some() { break; }
        }
        let status = match status { Some(status) => status, None => child.wait()? };
        Ok((out, err, status, sent_interrupt))
    })();
    signal_hook::low_level::unregister(int_handler);
    signal_hook::low_level::unregister(term_handler);
    result
}

fn strip_ansi_codes(s: &str) -> String {
    let re = regex::Regex::new(r"\x1b\[[0-9;]*[mK]").unwrap();
    re.replace_all(s, "").to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorMode { Bash, Psql }

impl EditorMode {
    fn label(self) -> &'static str { match self { Self::Bash => "Bash", Self::Psql => "PSQL" } }
}

#[derive(Debug)]
struct EditorSubmission {
    mode: EditorMode,
    script: String,
    pg_user: String,
    pg_database: String,
}

// Only the PostgreSQL role and database name are persisted; authentication
// remains the responsibility of libpq (~/.pgpass, peer auth, environment).
fn psql_connection_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("wcc").join("psql_connection.json"))
}

fn load_psql_connection(default_user: &str, default_database: &str) -> (String, String) {
    let Some(path) = psql_connection_path() else {
        return (default_user.to_owned(), default_database.to_owned());
    };
    let Ok(data) = fs::read_to_string(path) else {
        return (default_user.to_owned(), default_database.to_owned());
    };
    parse_psql_connection(&data, default_user, default_database)
}

fn parse_psql_connection(data: &str, default_user: &str, default_database: &str) -> (String, String) {
    let parsed = serde_json::from_str::<serde_json::Value>(data).ok();
    let field = |key: &str, fallback: &str| {
        parsed.as_ref()
            .and_then(|value| value.get(key))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(fallback)
            .to_owned()
    };
    (field("user", default_user), field("database", default_database))
}

fn save_psql_connection(user: &str, database: &str) -> Result<()> {
    if user.trim().is_empty() || database.trim().is_empty() {
        return Ok(()); // Never replace a valid saved connection with incomplete input.
    }
    let Some(path) = psql_connection_path() else { return Ok(()); };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(&serde_json::json!({
        "user": user,
        "database": database,
    }))?;
    // Write via a temporary file in the same directory to avoid partial JSON.
    let temp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let write_result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temp_path)?;
        file.write_all(&data)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp_path, &path)?;
        Ok(())
    })();
    if write_result.is_err() { let _ = fs::remove_file(&temp_path); }
    write_result
}

fn sql_history_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("wcc").join("sql_history"))
}

fn append_sql_history_entry(sql: &str) {
    if let Some(path) = sql_history_path() {
        if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}", serde_json::to_string(sql).unwrap_or_default());
        }
    }
}

fn read_sql_history() -> Vec<String> {
    sql_history_path().and_then(|path| fs::read_to_string(path).ok())
        .map(|content| content.lines().filter_map(|line| {
            let entry = serde_json::from_str::<String>(line).unwrap_or_else(|_| line.to_string());
            (!entry.trim().is_empty()).then_some(entry)
        }).collect()).unwrap_or_default()
}

fn wcc_history_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("wcc").join("history"))
}

fn append_wcc_history_entry(cmd: &str) {
    if let Some(path) = wcc_history_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(file, "{}", serde_json::to_string(cmd).unwrap_or_default());
        }
    }
}

fn read_wcc_history() -> Vec<String> {
    if let Some(path) = wcc_history_path() {
        if let Ok(content) = fs::read_to_string(path) {
            return content
                .lines()
                .filter_map(|line| {
                    // JSON strings keep multiline entries on one physical line;
                    // older history files used raw command lines.
                    let entry = serde_json::from_str::<String>(line)
                        .unwrap_or_else(|_| line.to_owned());
                    (!entry.trim().is_empty()).then_some(entry)
                })
                .collect();
        }
    }
    Vec::new()
}

fn run_cargo_build(release: bool, debug: bool, args: Vec<String>, output: bool, stream: bool) -> Result<()> {
    let config = load_unified_config()?;

    let is_release = if release {
        true
    } else if debug {
        false
    } else {
        config.wcc.default_cargo_mode == "release"
    };

    let mut cargo_args = vec!["build".to_string()];
    if is_release {
        cargo_args.push("--release".to_string());
    }
    cargo_args.extend(args);

    let timestamp = chrono::Local::now().format("%H:%M:%S %d.%m.%Y");
    let command_str = format!("cargo {}", cargo_args.join(" "));

    if !output && !stream { eprintln!("\x1b[36m📦 Running {}\x1b[0m # {}", command_str, timestamp); }

    let mut child = Command::new("cargo")
        .args(&cargo_args)
        .env("CARGO_TERM_COLOR", "always")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to run cargo build")?;

    let stdout = child.stdout.take().context("missing stdout")?;
    let stderr = child.stderr.take().context("missing stderr")?;

    let (tx, rx) = mpsc::channel();
    spawn_reader(stdout, tx.clone(), false);
    spawn_reader(stderr, tx, true);

    let mut out = StreamTail::new();
    let mut err = StreamTail::new();

    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Stdout(s) => {
                out.push(&s);
                if !output || stream { forward_live(&s, false, output)?; }
            }
            Msg::Stderr(s) => {
                err.push(&s);
                if !output || stream { forward_live(&s, true, output)?; }
            }
        }
    }

    let status = child.wait()?;

    let clean_stdout_str = strip_ansi_codes(&out.content);
    let clean_stderr_str = strip_ansi_codes(&err.content);

    emit_selected_output(&[command_str.clone()], &clean_stdout_str, &clean_stderr_str, status.code(), output, stream)?;

    if status.success() {
        if !output && !stream { eprintln!("\n\x1b[1;32m✓ Build successful\x1b[0m"); }
    } else {
        if !output && !stream { eprintln!("\n\x1b[1;31m✗ Build failed\x1b[0m"); }
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

fn run_cargo_run(release: bool, debug: bool, args: Vec<String>, output: bool, stream: bool) -> Result<()> {
    let config = load_unified_config()?;

    let is_release = if release {
        true
    } else if debug {
        false
    } else {
        config.wcc.default_cargo_mode == "release"
    };

    let mut cargo_args = vec!["run".to_string()];
    if is_release {
        cargo_args.push("--release".to_string());
    }
    cargo_args.extend(args);

    let timestamp = chrono::Local::now().format("%H:%M:%S %d.%m.%Y");
    let command_str = format!("cargo {}", cargo_args.join(" "));

    if !output && !stream { eprintln!("\x1b[36m🏃 Running {}\x1b[0m # {}", command_str, timestamp); }

    let mut child = Command::new("cargo")
        .args(&cargo_args)
        .env("CARGO_TERM_COLOR", "always")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to run cargo run")?;

    let stdout = child.stdout.take().context("missing stdout")?;
    let stderr = child.stderr.take().context("missing stderr")?;

    let (tx, rx) = mpsc::channel();
    spawn_reader(stdout, tx.clone(), false);
    spawn_reader(stderr, tx, true);

    let mut out = StreamTail::new();
    let mut err = StreamTail::new();

    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Stdout(s) => {
                out.push(&s);
                if !output || stream { forward_live(&s, false, output)?; }
            }
            Msg::Stderr(s) => {
                err.push(&s);
                if !output || stream { forward_live(&s, true, output)?; }
            }
        }
    }

    let status = child.wait()?;

    let clean_stdout_str = strip_ansi_codes(&out.content);
    let clean_stderr_str = strip_ansi_codes(&err.content);

    emit_selected_output(&[command_str.clone()], &clean_stdout_str, &clean_stderr_str, status.code(), output, stream)?;

    if status.success() {
        if !output && !stream { eprintln!("\n\x1b[1;32m✓ Run completed\x1b[0m"); }
    } else {
        if !output && !stream { eprintln!(
            "\n\x1b[1;31m✗ Run failed with exit code: {:?}\x1b[0m",
            status.code()
        ); }
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

fn update_cargo_mode(mode: &str) -> Result<()> {
    let config_path = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wcc/config.toml");

    let mut config: wcc::UnifiedConfig = if config_path.exists() {
        let data = fs::read_to_string(&config_path)?;
        toml::from_str(&data)?
    } else {
        wcc::UnifiedConfig::default()
    };

    config.wcc.default_cargo_mode = mode.to_string();

    let toml_str = toml::to_string_pretty(&config)?;
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&config_path, toml_str)?;

    println!("\x1b[32m✓ Updated default cargo mode to: {}\x1b[0m", mode);
    Ok(())
}

fn show_config() -> Result<()> {
    let config = load_unified_config()?;

    println!("\x1b[36m📋 Current wcc configuration:\x1b[0m");
    println!("  [wcc]");
    println!(
        "    default_cargo_mode: \x1b[33m{}\x1b[0m",
        config.wcc.default_cargo_mode
    );
    println!("  [wcn]");
    println!(
        "    show_time_in_header: {}",
        config.wcn.show_time_in_header
    );
    println!("  [wcp]");
    println!("    auto_backup: {}", config.wcp.auto_backup);
    println!("  [wcl]");
    println!(
        "    max_file_words_to_copy: {}",
        config.wcl.max_file_words_to_copy
    );
    println!("  [wcf]");
    println!("    auto_format: {}", config.wcf.auto_format);
    println!();
    println!("  Config file: \x1b[90m~/.config/wcc/config.toml\x1b[0m");

    Ok(())
}

fn run_psql_command(sql: &str, user: &str, database: &str, output: bool, stream: bool) -> Result<()> {
    use chrono::Local;
    anyhow::ensure!(!user.trim().is_empty(), "PostgreSQL user cannot be empty");
    anyhow::ensure!(!database.trim().is_empty(), "PostgreSQL database cannot be empty");
    append_sql_history_entry(sql);
    // Pass connection fields as arguments, never interpolate them into a shell.
    // -X ignores ~/.psqlrc; ON_ERROR_STOP makes SQL errors return a nonzero exit code.
    // -w prevents a hidden password prompt from hanging with stdin reserved for SQL.
    let display = format!("psql -X -w -v ON_ERROR_STOP=1 -U {} -d {} -f -\n{}", user, database, sql);
    if !output && !stream { eprintln!("\x1b[36m🔧 Running PSQL: user={} database={}\x1b[0m", user, database); }
    let mut command = Command::new("psql");
    command.args(["-X", "-w", "-v", "ON_ERROR_STOP=1", "-U", user, "-d", database, "-f", "-"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    isolate_command_group(&mut command);
    let mut child = command.spawn().context("Failed to spawn psql (is PostgreSQL client installed?)")?;
    {
        let mut stdin = child.stdin.take().context("missing psql stdin")?;
        stdin.write_all(sql.as_bytes())?;
    }
    let (out, err, status, interrupted) = capture_interruptible_child(child, output, stream)?;
    let code = if interrupted { Some(130) } else { status.code() };
    emit_selected_output(&[display], &out, &err, code, output, stream)?;
    if interrupted || !status.success() {
        if !output && !stream { eprintln!("\n✗ PSQL failed with exit code: {} # {}", code.unwrap_or(1), Local::now().format("%H:%M:%S %d.%m.%Y")); }
        std::process::exit(code.unwrap_or(1));
    }
    if !output && !stream { eprintln!("\n✓ PSQL completed; copied SQL output to clipboard"); }
    Ok(())
}

fn sql_highlight_line(input: &str, enabled: bool) -> Line<'static> {
    if !enabled { return Line::raw(input.to_string()); }
    let keywords = ["SELECT", "FROM", "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "ON", "AS", "GROUP", "BY", "ORDER", "LIMIT", "OFFSET", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "RETURNING", "CREATE", "TABLE", "ALTER", "DROP", "WITH", "RECURSIVE", "DISTINCT", "AND", "OR", "NOT", "NULL", "IS", "IN", "LIKE", "ILIKE", "HAVING", "UNION", "ALL", "CASE", "WHEN", "THEN", "ELSE", "END", "COUNT", "SUM", "AVG", "MIN", "MAX", "TRUE", "FALSE"];
    let mut spans = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if i+1 < chars.len() && chars[i] == '-' && chars[i+1] == '-' {
            spans.push(Span::styled(chars[i..].iter().collect::<String>(), Style::default().fg(Color::DarkGray)));
            break;
        }
        if chars[i] == '\'' {
            let start = i; i += 1;
            while i < chars.len() {
                if chars[i] == '\'' { i += 1; if i < chars.len() && chars[i] == '\'' { i += 1; } else { break; } }
                else { i += 1; }
            }
            spans.push(Span::styled(chars[start..i].iter().collect::<String>(), Style::default().fg(Color::Green)));
        } else if chars[i].is_alphanumeric() || chars[i] == '_' {
            let start = i; i += 1;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') { i += 1; }
            let word: String = chars[start..i].iter().collect();
            let color = if keywords.contains(&word.to_uppercase().as_str()) { Color::Magenta }
                else if word.chars().all(|c| c.is_ascii_digit()) { Color::Yellow } else { Color::Reset };
            spans.push(Span::styled(word, Style::default().fg(color)));
        } else {
            spans.push(Span::raw(chars[i].to_string())); i += 1;
        }
    }
    Line::from(spans)
}

fn run_shell_command(command: &str, output: bool, stream: bool) -> Result<()> {
    use chrono::Local;

    append_wcc_history_entry(command);

    let timestamp = Local::now().format("%H:%M:%S %d.%m.%Y");
    if !output && !stream { eprintln!("\x1b[36m🔧 Running: {}\x1b[0m # {}", command, timestamp); }

    // Bash + pipefail: a failure in any pipeline stage gives a nonzero status.
    // Fall back to POSIX sh if bash is not available.
    let shell = if Command::new("bash").arg("--version").stdout(Stdio::null())
        .stderr(Stdio::null()).status().is_ok() { "bash" } else { "sh" };
    let mut process = Command::new(shell);
    if shell == "bash" { process.arg("-o").arg("pipefail"); }
    process.arg("-c")
        .arg(command)
        .env("CARGO_TERM_COLOR", "always")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_command_group(&mut process);
    let child = process.spawn()
        .with_context(|| format!("Failed to run shell command: {}", command))?;

    let (out, err, status, interrupted) = capture_interruptible_child(child, output, stream)?;
    let timestamp_local = Local::now().format("%H:%M:%S %d.%m.%Y");
    let code = if interrupted { Some(130) } else { status.code() };
    emit_selected_output(&[command.to_string()], &out, &err, code, output, stream)?;

    if status.success() && !interrupted {
        if !output && !stream { eprintln!(
            "\n\x1b[1;32m✓ Command completed\x1b[0m # {}",
            timestamp_local
        ); }
    } else {
        if !output && !stream { eprintln!(
            "\n\x1b[1;31m✗ Command failed with exit code: {}\x1b[0m # {}",
            code.map(|code| code.to_string()).unwrap_or_else(|| "terminated by signal".into()),
            timestamp_local
        ); }
        std::process::exit(code.unwrap_or(1));
    }

    if !output && !stream { eprintln!("  Copied to clipboard!"); }

    Ok(())
}

fn run_watch_command(command: Vec<String>, output: bool, stream: bool) -> Result<()> {
    anyhow::ensure!(!command.is_empty(), "usage: wcc -- cmd args");
    let cmd_str = command.join(" ");
    append_wcc_history_entry(&cmd_str);

    let mut process = Command::new(&command[0]);
    process.args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_command_group(&mut process);
    let mut child = process.spawn()
        .with_context(|| format!("spawning {}", command[0]))?;
    if let Some(stdin) = child.stdin.take() { spawn_stdin_forwarder(stdin); }

    let (stdout, stderr, status, interrupted) = capture_interruptible_child(child, output, stream)?;
    let code = if interrupted { Some(130) } else { status.code() };
    emit_selected_output(&command, &stdout, &stderr, code, output, stream)?;
    if !output && !stream {
        eprintln!("\nCommand exited with code: {}", code.map_or_else(|| "terminated by signal".to_string(), |code| code.to_string()));
        eprintln!("  Copied to clipboard!");
    }
    if interrupted || !status.success() { std::process::exit(code.unwrap_or(1)); }
    Ok(())
}

fn is_shell_builtin_or_alias(command: &str) -> bool {
    let shell_constructs = [
        "&&", "||", "|", ">", ">>", "<", ";", "&", "$", "`", "(", ")",
    ];
    for construct in shell_constructs {
        if command.contains(construct) {
            return true;
        }
    }
    false
}

fn newest_first(mut entries: Vec<String>) -> Vec<String> {
    entries.reverse();
    entries
}

fn read_shell_history_merged() -> Result<Vec<String>> {
    // The history file is append-only (oldest first), while the editor's
    // history index 0 represents the most recent command.
    let mut lines: Vec<String> = newest_first(read_wcc_history());

    let home = std::env::var("HOME").context("HOME not set")?;
    let candidates = [
        format!("{home}/.zsh_history"),
        format!("{home}/.bash_history"),
        format!("{home}/.local/share/fish/fish_history"),
    ];

    for path in candidates {
        let p = Path::new(&path);
        if !p.exists() {
            continue;
        }

        // An unreadable optional shell history must not hide wcc's own history.
        let Ok(content) = fs::read_to_string(p) else { continue; };

        let mut new_lines: Vec<String> = if path.ends_with(".zsh_history") {
            content
                .lines()
                .filter_map(|line| {
                    line.split_once(';')
                        .map(|(_, cmd)| cmd.trim().to_string())
                })
                .filter(|s| !s.is_empty())
                .collect()
        } else if path.ends_with("fish_history") {
            content
                .lines()
                .filter_map(|line| line.strip_prefix("- cmd: ").map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            content
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        };

        new_lines.reverse();
        lines.extend(new_lines);
    }

    let mut seen = HashSet::new();
    lines.retain(|cmd| seen.insert(cmd.clone()));

    Ok(lines)
}

// A built-in multiline editor is used when `wcc` has no arguments.
// We deliberately avoid readline/fzf as they cannot conveniently edit whole scripts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorSnapshot { lines: Vec<String>, row: usize, col: usize, scroll: usize }

struct CommandEditor {
    lines: Vec<String>,
    row: usize,
    col: usize, // character index, not byte index
    scroll: usize,
    undo: Vec<EditorSnapshot>,
    redo: Vec<EditorSnapshot>,
}

impl CommandEditor {
    fn new(text: &str) -> Self {
        Self {
            lines: text.split('\n').map(str::to_owned).collect(),
            row: 0,
            col: 0,
            scroll: 0,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    fn content(&self) -> String {
        self.lines.join("\n")
    }

    fn snapshot(&self) -> EditorSnapshot {
        EditorSnapshot { lines: self.lines.clone(), row: self.row, col: self.col, scroll: self.scroll }
    }

    fn restore(&mut self, snapshot: EditorSnapshot) {
        self.lines = snapshot.lines;
        self.row = snapshot.row;
        self.col = snapshot.col;
        self.scroll = snapshot.scroll;
    }

    // One undo unit per editing action, including a whole bracketed paste or word deletion.
    fn edit(&mut self, action: impl FnOnce(&mut Self)) {
        let before = self.snapshot();
        action(self);
        if self.snapshot() != before {
            self.undo.push(before);
            if self.undo.len() > 500 { self.undo.remove(0); }
            self.redo.clear();
        }
    }

    fn undo(&mut self) -> bool {
        if let Some(previous) = self.undo.pop() {
            self.redo.push(self.snapshot());
            self.restore(previous);
            true
        } else { false }
    }

    fn redo(&mut self) -> bool {
        if let Some(next) = self.redo.pop() {
            self.undo.push(self.snapshot());
            self.restore(next);
            true
        } else { false }
    }

    fn absolute_col(&self) -> usize {
        self.lines[..self.row].iter().map(|l| l.chars().count() + 1).sum::<usize>() + self.col
    }

    fn set_absolute_col(&mut self, mut position: usize) {
        for (row, line) in self.lines.iter().enumerate() {
            let len = line.chars().count();
            if position <= len || row + 1 == self.lines.len() {
                self.row = row;
                self.col = position.min(len);
                return;
            }
            position -= len + 1;
        }
    }

    fn word_class(ch: char) -> u8 {
        if ch.is_whitespace() { 0 }
        else if ch.is_alphanumeric() || ch == '_' { 1 }
        else { 2 }
    }

    fn previous_word_boundary(&self) -> usize {
        let chars: Vec<char> = self.content().chars().collect();
        let mut pos = self.absolute_col();
        while pos > 0 && Self::word_class(chars[pos-1]) == 0 { pos -= 1; }
        if pos > 0 {
            let class = Self::word_class(chars[pos-1]);
            while pos > 0 && Self::word_class(chars[pos-1]) == class { pos -= 1; }
        }
        pos
    }

    fn next_word_boundary(&self) -> usize {
        let chars: Vec<char> = self.content().chars().collect();
        let mut pos = self.absolute_col();
        if pos < chars.len() && Self::word_class(chars[pos]) != 0 {
            let class = Self::word_class(chars[pos]);
            while pos < chars.len() && Self::word_class(chars[pos]) == class { pos += 1; }
        }
        while pos < chars.len() && Self::word_class(chars[pos]) == 0 { pos += 1; }
        pos
    }

    fn move_word_left(&mut self) { let position = self.previous_word_boundary(); self.set_absolute_col(position); }
    fn move_word_right(&mut self) { let position = self.next_word_boundary(); self.set_absolute_col(position); }

    fn delete_word_backward(&mut self) {
        let end = self.absolute_col();
        let start = self.previous_word_boundary();
        self.delete_char_range(start, end);
    }

    fn delete_word_forward(&mut self) {
        let start = self.absolute_col();
        let end = self.next_word_boundary();
        self.delete_char_range(start, end);
    }

    fn delete_char_range(&mut self, start: usize, end: usize) {
        if start >= end { return; }
        let text = self.content();
        let from = Self::byte_index(&text, start);
        let to = Self::byte_index(&text, end);
        let mut updated = text;
        updated.replace_range(from..to, "");
        self.lines = updated.split('\n').map(str::to_owned).collect();
        self.set_absolute_col(start);
    }

    fn byte_index(s: &str, char_index: usize) -> usize {
        s.char_indices().nth(char_index).map(|(index, _)| index).unwrap_or(s.len())
    }

    fn line_len(&self) -> usize {
        self.lines[self.row].chars().count()
    }

    fn insert(&mut self, text: &str) {
        for ch in text.chars() {
            if ch == '\n' { self.newline(); }
            else if ch != '\r' && ch != '\0' && (ch == '\t' || !ch.is_control()) {
                let byte = Self::byte_index(&self.lines[self.row], self.col);
                self.lines[self.row].insert(byte, ch);
                self.col += 1;
            }
        }
    }

    fn newline(&mut self) {
        let byte = Self::byte_index(&self.lines[self.row], self.col);
        let rest = self.lines[self.row].split_off(byte);
        self.row += 1;
        self.lines.insert(self.row, rest);
        self.col = 0;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let byte = Self::byte_index(&self.lines[self.row], self.col - 1);
            self.lines[self.row].remove(byte);
            self.col -= 1;
        } else if self.row > 0 {
            let rest = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.line_len();
            self.lines[self.row].push_str(&rest);
        }
    }

    fn delete(&mut self) {
        if self.col < self.line_len() {
            let byte = Self::byte_index(&self.lines[self.row], self.col);
            self.lines[self.row].remove(byte);
        } else if self.row + 1 < self.lines.len() {
            let rest = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&rest);
        }
    }

    fn move_row(&mut self, offset: isize) {
        self.row = (self.row as isize + offset).clamp(0, self.lines.len() as isize - 1) as usize;
        self.col = self.col.min(self.line_len());
    }
}

struct TerminalGuard { use_tty: bool }

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        if self.use_tty {
            if let Ok(tty) = fs::OpenOptions::new().write(true).open("/dev/tty") {
                // Crossterm's execute! calls by_ref(), which requires a sized
                // writer and is ambiguous on File (both Read and Write).
                // BufWriter<File> implements Write only and is sized.
                let mut writer = io::BufWriter::new(tty);
                let _ = execute!(writer, PopKeyboardEnhancementFlags, DisableBracketedPaste, LeaveAlternateScreen);
            }
        } else {
            let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags, DisableBracketedPaste, LeaveAlternateScreen);
        }
    }
}

// Zellij locked mode is the equivalent of Ctrl+G with the default Zellij
// keymap. Use the action API instead of writing Ctrl+G to the terminal: that
// could be delivered to the application, not to Zellij. A drop guard restores
// normal mode on editor exit, cancellation and error paths.
struct ZellijEditorLock { active: bool }

impl ZellijEditorLock {
    fn enter(enabled: bool) -> Self {
        if !enabled || std::env::var_os("ZELLIJ").is_none() {
            return Self { active: false };
        }
        match Command::new("zellij")
            .args(["action", "switch-mode", "locked"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => Self { active: true },
            Ok(status) => {
                eprintln!("wcc: Zellij lock failed (exit status {status}); continuing unlocked");
                Self { active: false }
            }
            Err(err) => {
                eprintln!("wcc: cannot lock Zellij: {err}; continuing unlocked");
                Self { active: false }
            }
        }
    }
}

impl Drop for ZellijEditorLock {
    fn drop(&mut self) {
        if self.active {
            match Command::new("zellij")
                .args(["action", "switch-mode", "normal"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
            {
                Ok(status) if status.success() => (),
                Ok(status) => eprintln!("wcc: failed to unlock Zellij (exit status {status}); press Ctrl+G"),
                Err(err) => eprintln!("wcc: failed to unlock Zellij ({err}); press Ctrl+G"),
            }
        }
    }
}

// Terminal key bindings, independent of Zellij's keymap. "none" disables a binding.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorKey { code: KeyCode, modifiers: KeyModifiers }

fn parse_editor_key(input: &str) -> Result<Option<EditorKey>> {
    let input = input.trim();
    if input.eq_ignore_ascii_case("none") || input.is_empty() { return Ok(None); }
    let pieces: Vec<_> = input.split('+').map(str::trim).collect();
    let mut modifiers = KeyModifiers::NONE;
    for token in &pieces[..pieces.len()-1] {
        match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
            "alt" | "meta" => modifiers |= KeyModifiers::ALT,
            "shift" => modifiers |= KeyModifiers::SHIFT,
            other => anyhow::bail!("invalid modifier '{other}' in key binding '{input}'"),
        }
    }
    let last = pieces[pieces.len()-1].to_ascii_lowercase();
    let code = match last.as_str() {
        "enter" | "return" => KeyCode::Enter,
        "up" => KeyCode::Up, "down" => KeyCode::Down,
        "left" => KeyCode::Left, "right" => KeyCode::Right,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab, "backspace" => KeyCode::Backspace,
        "home" => KeyCode::Home, "end" => KeyCode::End,
        "insert" => KeyCode::Insert, "delete" => KeyCode::Delete,
        "space" => KeyCode::Char(' '),
        _ if last.starts_with('f') && last[1..].parse::<u8>().is_ok() => {
            let n = last[1..].parse::<u8>()?;
            anyhow::ensure!((1..=24).contains(&n), "invalid function key: {input}");
            KeyCode::F(n)
        }
        _ if last.chars().count() == 1 => KeyCode::Char(last.chars().next().unwrap()),
        _ => anyhow::bail!("unsupported key binding: '{input}'"),
    };
    Ok(Some(EditorKey { code, modifiers }))
}

fn editor_key_matches(binding: &Option<EditorKey>, key: &crossterm::event::KeyEvent) -> bool {
    binding.as_ref().is_some_and(|bind| {
        (match (bind.code, key.code) {
            (KeyCode::Char(a), KeyCode::Char(b)) => a.eq_ignore_ascii_case(&b),
            (a, b) => a == b,
        }) && bind.modifiers ==
            (key.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT))
    })
}

// Lightweight Bash lexical highlighting. No parser subprocess, startup download or runtime
// dependency; strings/comments/operators/variables/keywords remain readable while editing.
fn bash_highlight_line(text: &str, enabled: bool) -> Line<'static> {
    if !enabled { return Line::from(text.to_owned()); }
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut i = 0;
    let mut word_start = true;
    while i < chars.len() {
        let start = i;
        let ch = chars[i];
        let color = if ch == '#' && (i == 0 || chars[i-1].is_whitespace() || ";|&(".contains(chars[i-1])) {
            i = chars.len(); Color::DarkGray
        } else if ch == '\'' || ch == '"' {
            let quote = ch; i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && quote == '"' && i+1 < chars.len() { i += 2; continue; }
                if chars[i] == quote { i += 1; break; }
                i += 1;
            }
            word_start = false; Color::Green
        } else if ch == '$' {
            i += 1;
            if i < chars.len() && (chars[i] == '{' || chars[i] == '(') {
                let opening = chars[i]; let closing = if opening == '{' { '}' } else { ')' };
                i += 1;
                let mut depth = 1;
                while i < chars.len() && depth > 0 {
                    if chars[i] == opening { depth += 1; }
                    if chars[i] == closing { depth -= 1; }
                    i += 1;
                }
            } else {
                while i < chars.len() && (chars[i].is_alphanumeric() || "_@?#*!-$".contains(chars[i])) { i += 1; }
            }
            word_start = false; Color::Yellow
        } else if "|&;<>".contains(ch) {
            while i < chars.len() && "|&;<>".contains(chars[i]) { i += 1; }
            word_start = true; Color::Magenta
        } else if ch.is_whitespace() {
            while i < chars.len() && chars[i].is_whitespace() { i += 1; }
            Color::Reset
        } else {
            while i < chars.len() && !chars[i].is_whitespace() && !"'\"$|&;<>".contains(chars[i]) { i += 1; }
            let word: String = chars[start..i].iter().collect();
            let keyword = matches!(word.as_str(), "if"|"then"|"else"|"elif"|"fi"|"for"|"while"|"until"|"do"|"done"|"case"|"esac"|"in"|"function"|"select"|"time"|"return"|"export"|"local");
            let command = word_start;
            word_start = false;
            if keyword { Color::Magenta }
            else if word.starts_with('-') { Color::Yellow }
            else if word.contains('=') && !word.starts_with('=') { Color::LightBlue }
            else if command { Color::Cyan } else { Color::Reset }
        };
        spans.push(Span::styled(chars[start..i].iter().collect::<String>(), Style::default().fg(color)));
    }
    Line::from(spans)
}

fn prompt_multiline_command(output: bool) -> Result<Option<EditorSubmission>> {
    if !io::stdin().is_terminal() || (!output && !io::stdout().is_terminal()) {
        anyhow::bail!("interactive wcc requires a terminal; use wcc 'script' or pipe a script into wcc -");
    }

    let config = load_unified_config()?;
    let run_key = parse_editor_key(&config.wcc.editor_run_key)?;
    let mode_key = parse_editor_key(&config.wcc.editor_mode_key)?;
    let run_alt_key = parse_editor_key(&config.wcc.editor_run_alt_key)?;
    let history_prev_key = parse_editor_key(&config.wcc.editor_history_prev_key)?;
    let history_next_key = parse_editor_key(&config.wcc.editor_history_next_key)?;
    let undo_key = parse_editor_key(&config.wcc.editor_undo_key)?;
    let redo_key = parse_editor_key(&config.wcc.editor_redo_key)?;
    let redo_alt_key = parse_editor_key(&config.wcc.editor_redo_alt_key)?;
    let word_left_key = parse_editor_key(&config.wcc.editor_word_left_key)?;
    let word_right_key = parse_editor_key(&config.wcc.editor_word_right_key)?;
    let delete_word_backward_key = parse_editor_key(&config.wcc.editor_delete_word_backward_key)?;
    let delete_word_forward_key = parse_editor_key(&config.wcc.editor_delete_word_forward_key)?;
    let bash_history = read_shell_history_merged().unwrap_or_else(|err| {
        eprintln!("wcc: unable to read shell history: {err:#}");
        newest_first(read_wcc_history())
    });
    let sql_history = newest_first(read_sql_history());
    let mut mode = EditorMode::Bash;
    let mut bash_draft = String::new();
    let mut sql_draft = String::new();
    let (mut pg_user, mut pg_database) = load_psql_connection(
        &config.wcc.editor_psql_user,
        &config.wcc.editor_psql_database,
    );
    // 0=body, 1=pg user, 2=pg database
    let mut focus: usize = 0;
    let mut editor = CommandEditor::new("");
    let mut history_index: Option<usize> = None;
    let mut draft = String::new();
    let mut editor_message = String::new();
    let _zellij_lock = ZellijEditorLock::enter(config.wcc.editor_zellij_lock);
    enable_raw_mode()?;
    let _guard = TerminalGuard { use_tty: output };
    // Kitty keyboard enhancement preserves Ctrl+Shift+Z as distinct from Ctrl+Z
    // on terminals/multiplexers that support the protocol.
    let mut terminal_output: Box<dyn Write> = if output {
        Box::new(fs::OpenOptions::new().write(true).open("/dev/tty")
            .context("-o interactive editor requires /dev/tty")?)
    } else {
        Box::new(io::stdout())
    };
    execute!(terminal_output, EnterAlternateScreen, EnableBracketedPaste,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
    let mut terminal = Terminal::new(CrosstermBackend::new(terminal_output))?;

    loop {
        terminal.draw(|frame| {
            let area = frame.size();
            let layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(if mode == EditorMode::Psql { 4 } else { 2 }), Constraint::Min(3), Constraint::Length(2)])
                .split(area);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("wcc ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                    Span::raw(format!("{} | {}: switch Bash/PSQL{}", mode.label(), config.wcc.editor_mode_key, if mode == EditorMode::Bash { " | pipefail enabled" } else { "" })),
                ])),
                layout[0],
            );
            if mode == EditorMode::Psql {
                let selected = |index: usize| if focus == index { "▶" } else { " " };
                frame.render_widget(Paragraph::new(format!("{} User: {}     {} Database: {}     Tab: next field", selected(1), pg_user, selected(2), pg_database)),
                    ratatui::layout::Rect { x: layout[0].x, y: layout[0].y + 2, width: layout[0].width, height: 1 });
            }
            let visible_height = layout[1].height.saturating_sub(2).max(1) as usize;
            if editor.row < editor.scroll {
                editor.scroll = editor.row;
            }
            if editor.row >= editor.scroll + visible_height {
                editor.scroll = editor.row + 1 - visible_height;
            }
            let lines: Vec<Line> = editor.lines.iter().enumerate().skip(editor.scroll)
                .take(visible_height)
                .map(|(i, text)| {
                    let mut spans = vec![Span::styled(format!("{:>3}  ", i + 1), Style::default().fg(Color::DarkGray))];
                    spans.extend(if mode == EditorMode::Bash {
                        bash_highlight_line(text, config.wcc.editor_syntax_highlighting).spans
                    } else { sql_highlight_line(text, config.wcc.editor_syntax_highlighting).spans });
                    Line::from(spans)
                })
                .collect();
            frame.render_widget(
                Paragraph::new(lines).block(Block::default().title(if mode == EditorMode::Bash { " Bash " } else { " SQL " }).borders(Borders::ALL)),
                layout[1],
            );
            let x = layout[1].x + 1 + 5 + editor.lines[editor.row].chars().take(editor.col)
                .map(|ch| if ch == '\t' { 1 } else { unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) })
                .sum::<usize>() as u16;
            let y = layout[1].y + 1 + (editor.row - editor.scroll) as u16;
            if focus == 0 || mode == EditorMode::Bash {
                frame.set_cursor(x.min(layout[1].right().saturating_sub(2)), y);
            } else {
                let prefix = if focus == 1 { "▶ User: " } else { "  User: " };
                let pg_col = if focus == 1 { prefix.len() + pg_user.chars().count() } else {
                    format!("{} User: {}     ▶ Database: {}", " ", pg_user, pg_database).chars().count()
                };
                frame.set_cursor((layout[0].x + pg_col as u16).min(layout[0].right().saturating_sub(1)), layout[0].y + 2);
            }
            frame.render_widget(
                Paragraph::new(format!("Enter: newline  {} / {}: run  {} / {}: history ({})  Esc: cancel{}",
                    config.wcc.editor_run_key, config.wcc.editor_run_alt_key,
                    config.wcc.editor_history_prev_key, config.wcc.editor_history_next_key,
                    if mode == EditorMode::Bash { bash_history.len() } else { sql_history.len() },
                    if editor_message.is_empty() { String::new() } else { format!("  |  {editor_message}") })),
                layout[2],
            );
        })?;

        match event::read()? {
            Event::Paste(text) => {
                if mode == EditorMode::Psql && focus != 0 {
                    let field = if focus == 1 { &mut pg_user } else { &mut pg_database };
                    field.push_str(&text.replace('\n', "").replace('\r', ""));
                } else { editor.edit(|ed| ed.insert(&text)); history_index = None; }
                editor_message.clear();
            }
            Event::Key(key) if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if editor_key_matches(&mode_key, &key) {
                    if mode == EditorMode::Bash {
                        bash_draft = editor.content(); mode = EditorMode::Psql;
                        editor = CommandEditor::new(&sql_draft);
                    } else {
                        sql_draft = editor.content(); mode = EditorMode::Bash;
                        editor = CommandEditor::new(&bash_draft);
                    }
                    focus = 0; history_index = None; draft.clear(); editor_message.clear();
                    continue;
                }
                if mode == EditorMode::Psql && key.code == KeyCode::Tab && !ctrl && !alt {
                    focus = (focus + 1) % 3; editor_message.clear(); continue;
                }
                if mode == EditorMode::Psql && focus != 0 && !ctrl && !alt {
                    let field = if focus == 1 { &mut pg_user } else { &mut pg_database };
                    match key.code {
                        KeyCode::Char(ch) => { field.push(ch); continue; }
                        KeyCode::Backspace => { field.pop(); continue; }
                        _ => {}
                    }
                }
                if editor_key_matches(&run_key, &key) || editor_key_matches(&run_alt_key, &key) {
                    if editor.content().trim().is_empty() {
                        editor_message = "Nothing to run; enter a command or recall history".into();
                        continue;
                    }
                    if mode == EditorMode::Psql && (pg_user.trim().is_empty() || pg_database.trim().is_empty()) {
                        editor_message = "PostgreSQL user and database are required".into(); continue;
                    }
                    break;
                }
                if key.code == KeyCode::Esc || (key.code == KeyCode::Char('c') && ctrl) {
                    save_psql_connection(&pg_user, &pg_database)
                        .context("unable to save last PSQL user/database")?;
                    return Ok(None);
                }
                // Redo before undo so distinct modifiers take precedence.
                if editor_key_matches(&redo_key, &key) || editor_key_matches(&redo_alt_key, &key) {
                    editor_message = if editor.redo() { "Redo" } else { "Nothing to redo" }.into();
                    history_index = None;
                } else if editor_key_matches(&undo_key, &key) {
                    editor_message = if editor.undo() { "Undo" } else { "Nothing to undo" }.into();
                    history_index = None;
                } else if editor_key_matches(&word_left_key, &key) {
                    editor.move_word_left(); editor_message.clear();
                } else if editor_key_matches(&word_right_key, &key) {
                    editor.move_word_right(); editor_message.clear();
                } else if editor_key_matches(&delete_word_backward_key, &key) {
                    editor.edit(|ed| ed.delete_word_backward()); editor_message.clear(); history_index = None;
                } else if editor_key_matches(&delete_word_forward_key, &key) {
                    editor.edit(|ed| ed.delete_word_forward()); editor_message.clear(); history_index = None;
                } else if editor_key_matches(&history_prev_key, &key) {
                        if history_index.is_none() { draft = editor.content(); }
                        let index = history_index.map_or(0, |i| i.saturating_add(1));
                        let history = if mode == EditorMode::Bash { &bash_history } else { &sql_history };
                        if let Some(command) = history.get(index) {
                            history_index = Some(index);
                            editor = CommandEditor::new(command);
                            editor_message = format!("History {}/{}", index + 1, history.len());
                        } else if history.is_empty() {
                            editor_message = "History empty: run a command first".into();
                        } else {
                            editor_message = "Oldest history entry reached".into();
                        }
                } else if editor_key_matches(&history_next_key, &key) {
                        let history = if mode == EditorMode::Bash { &bash_history } else { &sql_history };
                        match history_index {
                            Some(0) => { editor = CommandEditor::new(&draft); history_index = None; editor_message.clear(); }
                            Some(i) => {
                                let index = i - 1;
                                editor = CommandEditor::new(&history[index]);
                                history_index = Some(index);
                                editor_message = format!("History {}/{}", index + 1, history.len());
                            }
                            None => {}
                        }
                } else {
                match key.code {
                    KeyCode::Enter if !ctrl && !alt => editor.edit(|ed| ed.newline()),
                    KeyCode::Backspace if !ctrl && !alt => editor.edit(|ed| ed.backspace()),
                    KeyCode::Delete if !ctrl && !alt => editor.edit(|ed| ed.delete()),
                    KeyCode::Left if !ctrl && !alt => {
                        if editor.col > 0 { editor.col -= 1; }
                        else if editor.row > 0 { editor.row -= 1; editor.col = editor.line_len(); }
                    }
                    KeyCode::Right if !ctrl && !alt => {
                        if editor.col < editor.line_len() { editor.col += 1; }
                        else if editor.row + 1 < editor.lines.len() { editor.row += 1; editor.col = 0; }
                    }
                    KeyCode::Up if !ctrl && !alt => editor.move_row(-1),
                    KeyCode::Down if !ctrl && !alt => editor.move_row(1),
                    KeyCode::Home => editor.col = 0,
                    KeyCode::End => editor.col = editor.line_len(),
                    KeyCode::Tab if !ctrl && !alt => editor.edit(|ed| ed.insert("    ")),
                    KeyCode::Char('a') if ctrl => editor.col = 0,
                    KeyCode::Char('e') if ctrl => editor.col = editor.line_len(),
                    KeyCode::Char(ch) if !ctrl && !alt => editor.edit(|ed| ed.insert(&ch.to_string())),
                    _ => {}
                }
                }
            }
            _ => {}
        }
    }
    save_psql_connection(&pg_user, &pg_database)
        .context("unable to save last PSQL user/database")?;
    let script = editor.content();
    Ok((!script.trim().is_empty()).then_some(EditorSubmission { mode, script, pg_user, pg_database }))
}

// Runs source supplied by a pipe, redirected file, or explicit argument.
// This also shares the SQL connection state with the interactive editor.
fn run_typed_source(source: &str, kind: SourceType, user: Option<&str>, database: Option<&str>, output: bool, stream: bool) -> Result<()> {
    anyhow::ensure!(!source.trim().is_empty(), "no source code supplied");
    match kind {
        SourceType::Bash => {
            anyhow::ensure!(user.is_none() && database.is_none(), "--user/--database require --type sql");
            run_shell_command(source, output, stream)
        }
        SourceType::Sql => {
            let config = load_unified_config()?;
            let (last_user, last_database) = load_psql_connection(
                &config.wcc.editor_psql_user, &config.wcc.editor_psql_database,
            );
            let user = user.unwrap_or(&last_user);
            let database = database.unwrap_or(&last_database);
            anyhow::ensure!(!user.trim().is_empty(), "PostgreSQL user cannot be empty");
            anyhow::ensure!(!database.trim().is_empty(), "PostgreSQL database cannot be empty");
            // Persist connection metadata before execution: even failed SQL queries
            // should not discard an explicitly chosen role or database.
            if user != last_user || database != last_database {
                save_psql_connection(user, database)?;
            }
            run_psql_command(source, user, database, output, stream)
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.source_type.is_some() && cli.command.is_some() {
        anyhow::bail!("--type cannot be combined with build/run/config subcommands");
    }
    if cli.source_type != Some(SourceType::Sql) && (cli.pg_user.is_some() || cli.pg_database.is_some()) {
        anyhow::bail!("--user and --database require --type sql");
    }

    if cli.stream && matches!(cli.command, Some(Mode::Config { .. })) { anyhow::bail!("--stream is not supported with config"); }

    match cli.command {
        Some(Mode::Build {
            release,
            debug,
            args,
        }) => {
            run_cargo_build(release, debug, args, cli.output, cli.stream)?;
        }
        Some(Mode::Run {
            release,
            debug,
            args,
        }) => {
            run_cargo_run(release, debug, args, cli.output, cli.stream)?;
        }
        Some(Mode::Config {
            set_cargo_mode,
            show,
            init,
        }) => {
            if init {
                init_config()?;
            }
            if let Some(ref mode) = set_cargo_mode {
                let mode_lower = mode.to_lowercase();
                if mode_lower == "debug" || mode_lower == "release" {
                    update_cargo_mode(&mode_lower)?;
                } else {
                    eprintln!(
                        "\x1b[31mError: Invalid mode '{}'. Use 'debug' or 'release'.\x1b[0m",
                        mode
                    );
                    std::process::exit(1);
                }
            }
            if show {
                show_config()?;
            }
            if set_cargo_mode.is_none() && !show && !init {
                println!("\x1b[36m🔧 wcc config commands:\x1b[0m");
                println!("  wcc config --init                     Create default config file");
                println!("  wcc config --show                    Show current configuration");
                println!("  wcc config --set-cargo-mode debug    Set default cargo mode to debug");
                println!(
                    "  wcc config --set-cargo-mode release  Set default cargo mode to release"
                );
            }
        }
        None => {
            if let Some(kind) = cli.source_type {
                let script = if cli.cmd.is_empty() || (cli.cmd.len() == 1 && cli.cmd[0] == "-") {
                    // Do not open the editor for an explicit source type. Avoid
                    // silently reading an interactive terminal indefinitely.
                    anyhow::ensure!(!io::stdin().is_terminal(), "--type requires piped stdin, a redirected file, or inline source");
                    let mut script = String::new();
                    io::stdin().read_to_string(&mut script)?;
                    script
                } else {
                    cli.cmd.join(" ")
                };
                run_typed_source(&script, kind, cli.pg_user.as_deref(), cli.pg_database.as_deref(), cli.output, cli.stream)?;
            } else if cli.cmd.is_empty() {
                if !io::stdin().is_terminal() {
                    let mut script = String::new();
                    io::stdin().read_to_string(&mut script)?;
                    if !script.trim().is_empty() { run_shell_command(&script, cli.output, cli.stream)?; }
                } else if let Some(submission) = prompt_multiline_command(cli.output)? {
                    match submission.mode {
                        EditorMode::Bash => run_shell_command(&submission.script, cli.output, cli.stream)?,
                        EditorMode::Psql => run_psql_command(&submission.script, &submission.pg_user, &submission.pg_database, cli.output, cli.stream)?,
                    }
                }
            } else if cli.cmd.len() == 1 && cli.cmd[0] == "-" {
                let mut script = String::new();
                io::stdin().read_to_string(&mut script)?;
                anyhow::ensure!(!script.trim().is_empty(), "no script supplied on stdin");
                run_shell_command(&script, cli.output, cli.stream)?;
            } else {
                let command_str = cli.cmd.join(" ");
                if is_shell_builtin_or_alias(&command_str) {
                    run_shell_command(&command_str, cli.output, cli.stream)?;
                } else {
                    run_watch_command(cli.cmd, cli.output, cli.stream)?;
                }
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod interrupt_capture_tests {
    use super::*;

    #[test]
    fn captures_delayed_stdout_and_stderr_until_eof() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf 'first\\n'; sleep 0.05; printf 'last\\n'; printf 'warning\\n' >&2"])
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        isolate_command_group(&mut command);
        let child = command.spawn().expect("spawn test shell");
        let (stdout, stderr, status, interrupted) = capture_interruptible_child(child, true, false).unwrap();
        assert!(status.success());
        assert!(!interrupted);
        assert_eq!(stdout, "first\nlast\n");
        assert_eq!(stderr, "warning\n");
    }
}

#[cfg(test)]
mod multiline_editor_tests {
    #[test]
    fn shortcut_override_parsing() {
        let key = super::parse_editor_key("Ctrl+Enter").unwrap().unwrap();
        assert_eq!(key.code, crossterm::event::KeyCode::Enter);
        assert_eq!(key.modifiers, crossterm::event::KeyModifiers::CONTROL);
        assert_eq!(super::parse_editor_key("F7").unwrap().unwrap().code, crossterm::event::KeyCode::F(7));
        assert!(super::parse_editor_key("none").unwrap().is_none());
        assert!(super::parse_editor_key("Ctrl+Bogus").is_err());
    }

    #[test]
    fn configurable_word_and_undo_keys() {
        for key in ["Ctrl+Z", "Ctrl+Shift+Z", "Ctrl+Left", "Ctrl+Right", "Ctrl+Backspace", "Ctrl+Delete", "Alt+U"] {
            assert!(super::parse_editor_key(key).unwrap().is_some());
        }
        let key = super::parse_editor_key("Ctrl+Shift+Z").unwrap().unwrap();
        assert_eq!(key.modifiers, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let uppercase = crossterm::event::KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        assert!(super::editor_key_matches(&Some(key), &uppercase));
    }

    #[test]
    fn redo_fallback_is_distinct_from_undo() {
        let undo = super::parse_editor_key("Ctrl+Z").unwrap();
        let redo = super::parse_editor_key("Ctrl+Shift+Z").unwrap();
        let fallback = super::parse_editor_key("Alt+U").unwrap();
        let ctrl_z = crossterm::event::KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
        let ctrl_shift_z = crossterm::event::KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let alt_u = crossterm::event::KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT);
        assert!(super::editor_key_matches(&undo, &ctrl_z));
        assert!(!super::editor_key_matches(&redo, &ctrl_z));
        assert!(super::editor_key_matches(&redo, &ctrl_shift_z));
        assert!(!super::editor_key_matches(&undo, &ctrl_shift_z));
        assert!(super::editor_key_matches(&fallback, &alt_u));
    }

    #[test]
    fn shell_highlight_preserves_text() {
        for line in ["echo $HOME | grep foo # hello", "if test -f x; then echo 'yes'; fi", "printf \"%s\" \"hello\""] {
            let rendered = super::bash_highlight_line(line, true);
            let reconstructed: String = rendered.spans.iter().map(|span| span.content.as_ref()).collect();
            assert_eq!(reconstructed, line);
        }
    }

    use super::*;

    #[test]
    fn history_entries_are_loaded_newest_first() {
        // Wcc stores JSON strings, including whole multiline scripts, one per line.
        let old = "echo first".to_string();
        let recent = "echo second\nprintf ok | cat".to_string();
        let stored = vec![old.clone(), recent.clone()];
        let newest_first = super::newest_first(stored);
        assert_eq!(newest_first[0], recent);
        assert_eq!(newest_first[1], old);
    }

    #[test]
    fn multiline_insert_backspace_join_and_delete() {
        let mut editor = CommandEditor::new("");
        editor.insert("echo café\nprintf 'hello' | wc -c");
        assert_eq!(editor.lines.len(), 2);
        assert_eq!(editor.content(), "echo café\nprintf 'hello' | wc -c");
        editor.row = 1;
        editor.col = 0;
        editor.backspace();
        assert_eq!(editor.content(), "echo caféprintf 'hello' | wc -c");
        editor.col = 0;
        editor.delete();
        assert!(editor.content().starts_with("cho café"));
    }
}

#[cfg(test)]
mod output_mode_tests {
    use super::*;

    #[test]
    fn clipboard_payload_format_and_ansi_stripping() {
        let data = format_clipboard_payload(
            &["echo hi".to_owned()], "\x1b[31mred\x1b[0m\n", "\x1b[33mwarning\x1b[0m", Some(7)
        );
        assert!(data.starts_with("$ echo hi # "));
        // stdout already ends in a newline; the payload adds two more
        // before the stderr heading. Preserve command output verbatim.
        assert!(data.contains("[stdout]\nred\n\n\n[stderr]\nwarning\n\n[exit code]\n7"));
        assert!(!data.contains('\x1b'));
    }

    #[test]
    fn output_flag_parses_with_shell_and_cargo() {
        assert!(Cli::try_parse_from(["wcc", "-o", "echo hello"]).unwrap().output);
        assert!(Cli::try_parse_from(["wcc", "-o", "build"]).unwrap().output);
        assert!(Cli::try_parse_from(["wcc", "run", "-o"]).unwrap().output);
    }
}

#[cfg(test)]
mod psql_editor_tests {
    use super::*;

    #[test]
    fn psql_config_defaults_and_mode_key() {
        let config = wcc::config::WccConfig::default();
        assert_eq!(config.editor_psql_user, "postgres");
        assert_eq!(config.editor_psql_database, "postgres");
        assert_eq!(parse_editor_key(&config.editor_mode_key).unwrap().unwrap().code, KeyCode::F(2));
    }

    #[test]
    fn psql_config_can_override_connection_fields() {
        let config: wcc::config::WccConfig = toml::from_str(r#"
            default_cargo_mode = "debug"
            time_format = "%H:%M:%S"
            editor_mode_key = "F3"
            editor_psql_user = "custom_user"
            editor_psql_database = "custom_db"
        "#).unwrap();
        assert_eq!(config.editor_psql_user, "custom_user");
        assert_eq!(config.editor_psql_database, "custom_db");
        assert_eq!(config.editor_mode_key, "F3");
    }

    #[test]
    fn psql_connection_restores_saved_values() {
        let (user, database) = parse_psql_connection(
            r#"{"user":"analyst","database":"analytics"}"#,
            "postgres", "postgres",
        );
        assert_eq!((user.as_str(), database.as_str()), ("analyst", "analytics"));
    }

    #[test]
    fn psql_connection_falls_back_when_invalid_or_incomplete() {
        assert_eq!(parse_psql_connection("not json", "postgres", "default_db"),
            ("postgres".to_owned(), "default_db".to_owned()));
        assert_eq!(parse_psql_connection(r#"{"user":"", "database":"test"}"#,
            "postgres", "default_db"), ("postgres".to_owned(), "test".to_owned()));
    }

    #[test]
    fn sql_highlighter_preserves_text() {
        let sql = "SELECT 'a''b', count(*) FROM some_table -- note";
        let line = sql_highlight_line(sql, true);
        assert_eq!(line.spans.iter().map(|span| span.content.as_ref()).collect::<String>(), sql);
    }
}

#[cfg(test)]
mod typed_stdin_tests {
    use super::*;

    #[test]
    fn typed_source_flags_parse() {
        let cli = Cli::try_parse_from(["wcc", "--type", "sql", "-o", "-U", "postgres", "-d", "db"]).unwrap();
        assert_eq!(cli.source_type, Some(SourceType::Sql));
        assert_eq!(cli.pg_user.as_deref(), Some("postgres"));
        assert_eq!(cli.pg_database.as_deref(), Some("db"));
        assert!(cli.output);
        assert_eq!(Cli::try_parse_from(["wcc", "-t", "bash", "-o"]).unwrap().source_type, Some(SourceType::Bash));
        assert_eq!(Cli::try_parse_from(["wcc", "-t", "psql"]).unwrap().source_type, Some(SourceType::Sql));
    }

    #[test]
    fn blank_source_rejected() {
        assert!(run_typed_source("  \n  ", SourceType::Bash, None, None, true, false).is_err());
    }
}

#[cfg(test)]
mod streaming_mode_tests {
    use super::*;

    #[test]
    fn streaming_flag_parses_in_both_output_modes() {
        let cli = Cli::try_parse_from(["wcc", "--stream", "-o", "--", "echo", "hi"]).unwrap();
        assert!(cli.stream);
        assert!(cli.output);
        let cli = Cli::try_parse_from(["wcc", "--stream", "-t", "sql"]).unwrap();
        assert!(cli.stream);
        assert!(!cli.output);
    }

    #[test]
    fn streams_preserve_separate_stdout_and_stderr_until_eof() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf early; sleep 0.02; printf late; printf warning >&2"])
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        isolate_command_group(&mut command);
        let child = command.spawn().unwrap();
        let (out, err, status, _) = capture_interruptible_child(child, true, false).unwrap();
        assert_eq!(out, "earlylate");
        assert_eq!(err, "warning");
        assert!(status.success());
    }
}
