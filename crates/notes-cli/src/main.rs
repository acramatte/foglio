use clap::{CommandFactory, Parser, Subcommand};
use notes_core::ErrorCode;
use notes_core::{Error, Library, Result};
use serde_json::{Value, json};
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use update::UpdateOutcome;

mod update;

#[derive(Parser)]
#[command(
    name = "notes",
    version,
    about = "Foglio: local-first Markdown notes",
    after_help = "Linux local filesystems only. Delete is permanent: --yes or interactive confirmation required. Paths are library-relative .md paths; no IDs or adoption required. Exit codes: 0 success; 1 operational/partial; 2 usage; 3 not found; 4 conflict/busy; 5 doctor found issues. doctor is read-only; reindex is the explicit cache repair. JSON emits result, diagnostics, incomplete, error. Search is literal by default; --phrase/--prefix/--smart are explicit. rescan/reindex read all notes. No sync/watcher commands. update is the only command that uses the network (GitHub releases)."
)]
struct Cli {
    #[arg(long, global = true)]
    library: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create/select a library without modifying existing Markdown files.
    Init { directory: PathBuf },
    #[command(flatten)]
    Library(LibraryCommand),
    /// Install the latest signed GitHub release of this CLI where it is installed, then run doctor.
    Update {
        /// Reinstall the latest release even when already up to date.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum LibraryCommand {
    /// Create an ordinary Markdown note. Filename defaults to title with spaces replaced by hyphens.
    New {
        title: String,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    List,
    /// Search title, body, path and tags through the disposable index.
    Search {
        query: String,
        #[arg(long, conflicts_with_all = ["prefix", "smart"])]
        phrase: bool,
        #[arg(long, conflicts_with = "smart")]
        prefix: bool,
        /// Complete words first, then words starting with each query token.
        #[arg(long)]
        smart: bool,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        folder: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Content-check every note and reconcile the index (no adoption).
    Rescan,
    /// Reconstruct all derived tables from Markdown (no note writes).
    Reindex,
    /// Reconcile metadata candidates and report actual index/process state.
    Status,
    /// Read-only source/cache health check. Reports issues with exit 5; repair explicitly with reindex.
    Doctor,
    /// Print the complete Markdown document.
    Show {
        path: String,
    },
    /// Move to a complete relative .md destination without overwriting.
    Move {
        path: String,
        destination: String,
    },
    /// Permanently delete one note.
    Delete {
        path: String,
        #[arg(long)]
        yes: bool,
    },
    Tags,
    Tag {
        #[command(subcommand)]
        command: TagCommand,
    },
}

#[derive(Subcommand)]
enum TagCommand {
    Add { path: String, tag: String },
    Remove { path: String, tag: String },
}

struct Output {
    result: Value,
    diagnostics: Value,
    incomplete: bool,
    human: String,
}

fn execute(library: Option<&Path>, command: &Command) -> Result<Output> {
    match command {
        Command::Update { force } => run_update(library, *force),
        Command::Init { directory } => {
            if library.is_some() {
                return Err(Error::new(
                    ErrorCode::Usage,
                    "init directory and --library are mutually exclusive",
                ));
            }
            let (lib, r) = Library::init(directory)?;
            Ok(Output {
                result: json!({"root":lib.root(),"notes":r.summaries()}),
                diagnostics: json!(r.diagnostics),
                incomplete: r.incomplete,
                human: format!(
                    "Selected {}\n{} notes\n",
                    lib.root().display(),
                    r.notes.len()
                ),
            })
        }
        Command::Library(command) => execute_library(library, command),
    }
}

fn execute_library(library: Option<&Path>, command: &LibraryCommand) -> Result<Output> {
    let lib = Library::resolve(library)?;
    let mut diagnostics = json!([]);
    let mut incomplete = false;
    let (result, human) = match command {
        LibraryCommand::Search {
            query,
            phrase,
            prefix,
            smart,
            tag,
            folder,
            limit,
        } => {
            use notes_core::search::{SearchMode, SearchQuery};
            let q = SearchQuery {
                text: query.clone(),
                mode: if *phrase {
                    SearchMode::Phrase
                } else if *prefix {
                    SearchMode::Prefix
                } else if *smart {
                    SearchMode::Smart
                } else {
                    SearchMode::Literal
                },
                tag: tag.clone(),
                folder: folder.clone(),
                limit: *limit,
            };
            let report = lib.search(&q)?;
            diagnostics = json!(report.status.diagnostics);
            incomplete = report.status.incomplete;
            let human = report
                .hits
                .iter()
                .map(|h| format!("{}\t{}\n{}\n", h.path, h.title, h.snippet))
                .collect();
            (json!(report), human)
        }
        LibraryCommand::Doctor => {
            let report = lib.doctor()?;
            diagnostics = json!(report.diagnostics);
            incomplete = report.incomplete;
            let mut human = format!(
                "Foglio {} (CLI + index)\n{} discovered; {} indexed; {} stale; {} orphan; {} unindexed\nRead-only inspection; repair derived state explicitly with reindex.\n",
                report.version,
                report.discovered_notes,
                report.indexed_notes,
                report.stale_notes,
                report.orphan_records,
                report.unindexed_notes,
            );
            if let Some(path) = &report.cache_path {
                human.push_str(&format!("Disposable index: {}\n", path.display()));
            }
            (json!(report), human)
        }
        LibraryCommand::Rescan | LibraryCommand::Reindex | LibraryCommand::Status => {
            let status = match command {
                LibraryCommand::Rescan => lib.rescan()?,
                LibraryCommand::Reindex => lib.reindex()?,
                _ => lib.status()?,
            };
            diagnostics = json!(status.diagnostics);
            incomplete = status.incomplete;
            let human = format!(
                "{} discovered; {} indexed; {} stale\n{} parsed; {} reused\nWatcher: inactive (this process)\n",
                status.discovered_notes,
                status.indexed_notes,
                status.stale_notes,
                status.parsed_notes,
                status.reused_notes
            );
            (json!(status), human)
        }
        LibraryCommand::New {
            title,
            path,
            body,
            tags,
        } => {
            notes_core::validate_note_title(title)?;
            let path = path
                .clone()
                .map_or_else(|| notes_core::default_note_path(title), Ok)?;
            let e = lib.create(
                &path,
                &body.clone().unwrap_or_else(|| format!("# {title}\n")),
                tags,
            )?;
            (json!(e), format!("{}\n", e.path))
        }
        LibraryCommand::List | LibraryCommand::Tags => {
            let r = lib.scan()?;
            diagnostics = json!(r.diagnostics);
            incomplete = r.incomplete;
            if matches!(command, LibraryCommand::Tags) {
                let mut tags: Vec<_> = r
                    .notes
                    .iter()
                    .flat_map(|e| e.document.tags.clone())
                    .collect();
                tags.sort();
                tags.dedup();
                (json!(tags), tags.join("\n") + "\n")
            } else {
                let human = r
                    .notes
                    .iter()
                    .map(|e| format!("{}\t{}\n", e.path, e.document.title))
                    .collect();
                (json!(r.summaries()), human)
            }
        }
        LibraryCommand::Show { path } => {
            let e = lib.get(path)?;
            (json!(e), e.document.source)
        }
        LibraryCommand::Move { path, destination } => {
            let e = lib.get(path)?;
            let c = lib.move_note(path, &e.document.revision, destination)?;
            incomplete = !c.durability_confirmed;
            (json!(c), format!("Moved to {destination}\n"))
        }
        LibraryCommand::Delete { path, yes } => {
            let e = lib.get(path)?;
            if !yes {
                if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                    return Err(Error::new(
                        ErrorCode::Usage,
                        "permanent deletion requires --yes in noninteractive use",
                    ));
                }
                eprint!("Permanently delete {}? Type yes: ", e.path);
                io::stderr().flush()?;
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                if answer.trim() != "yes" {
                    return Err(Error::new(ErrorCode::Cancelled, "deletion cancelled"));
                }
            }
            let c = lib.delete(path, &e.document.revision)?;
            incomplete = !c.durability_confirmed;
            (json!(c), format!("Deleted {}\n", e.path))
        }
        LibraryCommand::Tag { command } => {
            let (path, tag, add) = match command {
                TagCommand::Add { path, tag } => (path, tag, true),
                TagCommand::Remove { path, tag } => (path, tag, false),
            };
            let e = lib.get(path)?;
            let c = lib.tag(path, &e.document.revision, tag, add)?;
            incomplete = !c.durability_confirmed;
            (json!(c), format!("Updated tags for {}\n", e.path))
        }
    };
    Ok(Output {
        result,
        diagnostics,
        incomplete,
        human,
    })
}

fn run_update(library: Option<&Path>, force: bool) -> Result<Output> {
    Ok(format_update_outcome(update::run(force)?, library))
}

fn format_update_outcome(outcome: UpdateOutcome, library: Option<&Path>) -> Output {
    match outcome {
        UpdateOutcome::UpToDate { current, latest } => {
            let current = current.to_string();
            let latest = latest.to_string();
            Output {
                human: format!("notes {current} is up to date (latest release: {latest}).\n"),
                result: json!({
                    "current": current,
                    "latest": latest,
                    "updated": false,
                    "path": null,
                    "doctor": null,
                }),
                diagnostics: json!([]),
                incomplete: false,
            }
        }
        UpdateOutcome::Updated {
            current,
            latest,
            path,
        } => {
            let current = current.to_string();
            let latest = latest.to_string();
            let mut child = std::process::Command::new(&path);
            if let Some(library) = library {
                child.arg("--library").arg(library);
            }
            let report = child
                .args(["--json", "doctor"])
                .output()
                .ok()
                .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok());
            let check = match &report {
                Some(v) if v["error"].is_null() && v["incomplete"] == false => {
                    "Doctor: no issues found.".to_string()
                }
                Some(v) if v["error"].is_null() => format!(
                    "Doctor: {} issue(s) found; run `notes doctor` for details.",
                    v["diagnostics"].as_array().map_or(0, Vec::len)
                ),
                Some(v) => {
                    let error = v["error"]["message"].as_str().unwrap_or("unknown error");
                    match library {
                        Some(library) => {
                            format!("Doctor: could not check {}: {error}", library.display())
                        }
                        None => format!(
                            "Doctor: not run; no selected library could be opened ({error}). Pass --library to check one."
                        ),
                    }
                }
                None => "Doctor: could not run the new binary's doctor.".to_string(),
            };
            let human = format!(
                "Updated {} ({current} -> {latest}); verified signature, checksum and version.\n{check}\n",
                path.display()
            );
            Output {
                result: json!({
                    "current": current,
                    "latest": latest,
                    "updated": true,
                    "path": path,
                    "doctor": report.unwrap_or(Value::Null),
                }),
                diagnostics: json!([]),
                incomplete: false,
                human,
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    let wants_json = args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json");
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) if !error.use_stderr() => {
            let _ = error.print();
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            if wants_json {
                println!(
                    "{}",
                    json!({"result":null,"diagnostics":[],"incomplete":true,
                    "error": Error::new(ErrorCode::Usage, error.to_string())})
                );
            } else {
                let _ = error.print();
            }
            return ExitCode::from(2);
        }
    };
    let Some(command) = &cli.command else {
        let _ = Cli::command().print_help();
        return ExitCode::SUCCESS;
    };
    match execute(cli.library.as_deref(), command) {
        Ok(o) => {
            if cli.json {
                println!(
                    "{}",
                    json!({"result":o.result,"diagnostics":o.diagnostics,"incomplete":o.incomplete,"error":null})
                );
            } else {
                print!("{}", o.human);
                if let Some(ds) = o.diagnostics.as_array() {
                    for d in ds {
                        eprintln!(
                            "{}: {}: {}",
                            d["path"].as_str().unwrap_or(""),
                            d["code"].as_str().unwrap_or(""),
                            d["message"].as_str().unwrap_or("")
                        );
                        if let Some(action) = d["action"].as_str() {
                            eprintln!("  Action: {action}");
                        }
                    }
                }
                if o.incomplete {
                    eprintln!("incomplete: inspect diagnostics or commit durability");
                }
            }
            ExitCode::from(
                if o.incomplete && matches!(command, Command::Library(LibraryCommand::Doctor)) {
                    5
                } else {
                    u8::from(o.incomplete)
                },
            )
        }
        Err(e) => {
            let code = match e.code.as_str() {
                "usage" | "path" | "metadata" => 2,
                "not_found" => 3,
                "conflict" | "ambiguous" | "busy" | "exists" => 4,
                _ => 1,
            };
            if cli.json {
                println!(
                    "{}",
                    json!({"result":null,"diagnostics":[],"incomplete":true,"error":e})
                );
            } else {
                eprintln!("{e}");
            }
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn write_doctor_stub(dir: &Path, payload: &str) -> PathBuf {
        let bin = dir.join("notes");
        fs::write(&bin, format!("#!/bin/sh\nprintf '%s\\n' '{payload}'\n")).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[test]
    fn up_to_date_outcome_never_runs_doctor_and_populates_clean_envelope() {
        let out = format_update_outcome(
            UpdateOutcome::UpToDate {
                current: "0.6.1".parse().unwrap(),
                latest: "0.6.1".parse().unwrap(),
            },
            None,
        );
        assert_eq!(
            out.human,
            "notes 0.6.1 is up to date (latest release: 0.6.1).\n"
        );
        assert_eq!(out.result["updated"], false);
        assert!(out.result["path"].is_null());
        assert!(out.result["doctor"].is_null());
    }

    #[test]
    fn updated_outcome_embeds_new_binary_doctor_report_and_forwards_library() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("args.txt");
        let bin = dir.path().join("notes");
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '%s\\n' '{{\"result\":{{\"ok\":true}},\"diagnostics\":[],\"incomplete\":false,\"error\":null}}'\n",
                seen.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let lib = dir.path().join("my-notes");
        let out = format_update_outcome(
            UpdateOutcome::Updated {
                current: "0.6.1".parse().unwrap(),
                latest: "0.6.2".parse().unwrap(),
                path: bin.clone(),
            },
            Some(&lib),
        );
        assert!(
            out.human.contains("Doctor: no issues found."),
            "{}",
            out.human
        );
        assert_eq!(out.result["updated"], true);
        assert_eq!(out.result["doctor"]["result"]["ok"], true);
        assert_eq!(
            fs::read_to_string(&seen)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["--library", lib.to_str().unwrap(), "--json", "doctor"]
        );

        let issues_bin = write_doctor_stub(
            dir.path(),
            r#"{"result":{},"diagnostics":[{"code":"stale"},{"code":"orphan"}],"incomplete":true,"error":null}"#,
        );
        let issues = format_update_outcome(
            UpdateOutcome::Updated {
                current: "0.6.1".parse().unwrap(),
                latest: "0.6.2".parse().unwrap(),
                path: issues_bin,
            },
            None,
        );
        assert!(
            issues
                .human
                .contains("Doctor: 2 issue(s) found; run `notes doctor` for details."),
            "{}",
            issues.human
        );

        let err_bin = write_doctor_stub(
            dir.path(),
            r#"{"result":null,"diagnostics":[],"incomplete":true,"error":{"code":"not_found","message":"no library selected"}}"#,
        );
        let no_lib = format_update_outcome(
            UpdateOutcome::Updated {
                current: "0.6.1".parse().unwrap(),
                latest: "0.6.2".parse().unwrap(),
                path: err_bin.clone(),
            },
            None,
        );
        assert!(
            no_lib.human.contains("Pass --library to check one."),
            "{}",
            no_lib.human
        );
        let bad_lib = format_update_outcome(
            UpdateOutcome::Updated {
                current: "0.6.1".parse().unwrap(),
                latest: "0.6.2".parse().unwrap(),
                path: err_bin,
            },
            Some(&lib),
        );
        assert!(
            bad_lib.human.contains(&format!(
                "Doctor: could not check {}: no library selected",
                lib.display()
            )),
            "{}",
            bad_lib.human
        );
    }
}
