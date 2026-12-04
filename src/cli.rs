//! clap(derive) front door for the five primary subcommands (CLI-CLAP-001,
//! 2026-12-03 user order, interface-consolidation item 2): `status` / `hosts` / `seat` /
//! `review` / `load` get typed `--help`, typed flags and per-argument error
//! messages instead of hand-rolled `usage:` strings. Config resolution for
//! these commands is `--config FILE` > `$FLEETD_CONFIG` > the two-level
//! default discovery (`~/.fleetd/fleet.toml`, legacy `~/.hermes/fleet.toml`).
//!
//! The rest of the surface (serve, tray, agent, dispatch, iroh, cred, ...)
//! stays on the legacy parser in main.rs — migration is per-subcommand,
//! the same seam discipline as the libtmux faces. Execution lives in
//! main.rs (`run_cli`) so the faces stay next to their siblings; this file
//! is types only.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "fleetd",
    version,
    about = "fleet control plane: seats, hosts, dispatch, review",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Config file. Default order: this flag, then $FLEETD_CONFIG, then
    /// ~/.fleetd/fleet.toml (legacy ~/.hermes/fleet.toml).
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Fleet overview: SEATS (who runs what) + HOSTS (health) + 1d progress
    Status,
    /// Registered hosts: reachability, live load, caps
    Hosts,
    /// Seat control: list / stop / enable / register / gate-check / bootstrap / fire / send
    Seat {
        #[command(subcommand)]
        cmd: SeatCmd,
    },
    /// Seat feed ledger (AUTO-DISPATCH-001 ⑥): what the auto-feeder fed
    SeatFeed {
        /// Subcommand: list (the default when omitted)
        #[command(subcommand)]
        cmd: Option<SeatFeedCmd>,
    },
    /// Dispatch review queue: list / pass / fail / auto
    Review {
        #[command(subcommand)]
        cmd: ReviewCmd,
    },
    /// Host load table and samples (loadguard)
    Load {
        /// Host name for the single-host load view ("show" = the table)
        host: Option<String>,
        /// Acceptance-hook thresholds (production values live in fleet.toml
        /// [loadguard]); each overrides the config for this run only.
        #[command(flatten)]
        overrides: LoadOverrides,
        /// Subcommand: sample | sample-remote. Omit for the load table.
        #[command(subcommand)]
        cmd: Option<LoadCmd>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SeatFeedCmd {
    /// Recent seat_feed rows, newest first (what was fed and pointed at)
    List {
        /// How many rows to show
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
}

#[derive(Subcommand, Debug)]
pub enum SeatCmd {
    /// Kill the seat's tmux session + processes and gate it (no auto-start)
    Stop { /// Seat name
        name: String,
    },
    /// Gate only — dispatch refuses until `seat enable` (session stays)
    Disable { /// Seat name
        name: String,
    },
    /// Clear a seat's gate (back to idle)
    Enable { /// Seat name
        name: String,
    },
    /// Ledger seat table: status, gate, who stopped it, executor
    List,
    /// Register a seat's executor environment
    Register {
        /// Seat name
        name: String,
        /// tmux | container | native | vm | stream (default tmux)
        #[arg(long)]
        executor: Option<String>,
    },
    /// Print ALLOWED or DISABLED for a seat (the gate check dispatch does)
    GateCheck {
        /// Seat name
        name: String,
    },
    /// Create a fleet-native seat: tmux session + fleetd MCP + claude + KB injection
    Bootstrap {
        /// Seat name (session and workspace dir share it)
        name: String,
        /// Workspace root (default /home/cui/workspaces)
        workdir: Option<String>,
        /// SEAT-CHANNEL-STREAM: no tmux — fleetd spawns claude -p
        /// stream-json per turn and reads the event stream (also the
        /// Windows-node face). Registered as executor=stream.
        #[arg(long)]
        stream: bool,
        /// SEAT-CHANNEL-STREAM ④: the agent driving the seat's turns
        /// (claude default; codex rides the same channel via `codex exec
        /// --json`). Stream seats only.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Paste a task file into a live seat and press Enter
    Fire {
        /// Seat name
        name: String,
        /// Task file path
        task: String,
        /// POST the seat's next terminal event to this url (CLI-002)
        #[arg(long)]
        callback: Option<String>,
    },
    /// Paste a message into a live seat with verified delivery
    Send {
        /// Seat name
        name: String,
        /// Message text (rest of the line, joined with spaces)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        message: Vec<String>,
    },
    /// Read a seat's stream: tmux seat -> the attach command; stream seat
    /// -> the channel transcript tail (-f follows live)
    Attach {
        /// Seat name
        name: String,
        /// Transcript lines to show (default 50)
        #[arg(long)]
        lines: Option<usize>,
        /// Follow the stream live (ctrl-c ends observation)
        #[arg(short = 'f', long)]
        follow: bool,
        /// Watch from another machine: the flagship's HTTP face
        /// (http://host:port[/path]) — the seat stream is consumed over
        /// that face instead of reading a local channel
        #[arg(long, value_name = "URL")]
        via: Option<String>,
    },
    /// Internal: the stream-channel runner (fleetd spawns this itself;
    /// not part of the operator surface)
    StreamRun {
        /// Seat name
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ReviewCmd {
    /// Dispatches awaiting adversarial review (STALE>24h / USER-VERIFY /
    /// ESCALATED flags, per-seat dirty count)
    List,
    /// Pass a dispatch — evidence is required, no evidence no done
    Pass {
        /// Dispatch id (see review list)
        id: i64,
        /// Evidence path: command output / screenshot / test result file
        #[arg(long)]
        evidence: String,
    },
    /// Bounce a dispatch back to its seat — reason is required
    Fail {
        /// Dispatch id (see review list)
        id: i64,
        /// What failed and why (recorded in the ledger)
        #[arg(long)]
        reason: String,
    },
    /// Checker-seat pass over the review backlog (or one dispatch by id)
    Auto {
        /// Only check this dispatch id
        id: Option<i64>,
    },
}

#[derive(Subcommand, Debug, PartialEq)]
pub enum LoadCmd {
    /// Sample this host now (one loadguard round)
    Sample,
    /// Ask a remote ship for a sample now
    SampleRemote {
        /// Host name from fleet.toml
        host: String,
    },
}

/// Acceptance-hook threshold overrides for `load` (LOADGUARD-001: the
/// production thresholds belong in fleet.toml [loadguard]; these flags
/// exist so acceptance tests can shrink windows without editing config).
#[derive(Args, Debug, Default)]
pub struct LoadOverrides {
    /// Seconds CPU must stay over the line before the gate trips
    #[arg(long)]
    pub cpu_sustain_secs: Option<i64>,
    /// Seconds CPU must stay under the line before the gate recovers
    #[arg(long)]
    pub recover_secs: Option<i64>,
    /// Disk percent that freezes dispatch
    #[arg(long)]
    pub disk_frozen: Option<f64>,
    /// Disk percent that alerts
    #[arg(long)]
    pub disk_alert: Option<f64>,
    /// Max age of a load sample before it reads as stale
    #[arg(long)]
    pub sample_max_age: Option<i64>,
}

/// True when argv's first word routes to the clap front door (main.rs asks
/// this before touching the legacy parser).
pub fn routes(word: Option<&str>) -> bool {
    matches!(word, Some("status" | "hosts" | "seat" | "seat-feed" | "review" | "load"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("parse {argv:?}: {e}"))
    }

    #[test]
    fn routes_table() {
        for word in ["status", "hosts", "seat", "seat-feed", "review", "load"] {
            assert!(routes(Some(word)), "{word} should route to clap");
        }
        for word in [Some("serve"), Some("tray"), Some("agent"), Some("dispatch"), Some("job"), None] {
            assert!(!routes(word), "{word:?} must stay on the legacy parser");
        }
    }

    #[test]
    fn parses_each_subcommand_shape() {
        let cli = parse(&["fleetd", "status"]);
        assert!(matches!(cli.command, Command::Status));
        assert_eq!(cli.config, None);

        let cli = parse(&["fleetd", "--config", "/tmp/x.toml", "hosts"]);
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/x.toml")));

        let cli = parse(&["fleetd", "seat", "stop", "falcon"]);
        match cli.command {
            Command::Seat {
                cmd: SeatCmd::Stop { name },
            } => assert_eq!(name, "falcon"),
            other => panic!("seat stop parsed as {other:?}"),
        }

        // send takes the rest of the line, hyphens included
        let cli = parse(&["fleetd", "seat", "send", "beacon", "fix --hard the thing"]);
        match cli.command {
            Command::Seat {
                cmd: SeatCmd::Send { name, message },
            } => {
                assert_eq!(name, "beacon");
                assert_eq!(message.join(" "), "fix --hard the thing");
            }
            other => panic!("seat send parsed as {other:?}"),
        }

        let cli = parse(&[
            "fleetd",
            "review",
            "pass",
            "42",
            "--evidence",
            "evidence/x.txt",
        ]);
        match cli.command {
            Command::Review {
                cmd: ReviewCmd::Pass { id, evidence },
            } => {
                assert_eq!(id, 42);
                assert_eq!(evidence, "evidence/x.txt");
            }
            other => panic!("review pass parsed as {other:?}"),
        }

        // load: subcommand, single host, and threshold overrides all parse
        let cli = parse(&["fleetd", "load", "sample"]);
        match cli.command {
            Command::Load {
                cmd: Some(LoadCmd::Sample),
                ..
            } => {}
            other => panic!("load sample parsed as {other:?}"),
        }
        let cli = parse(&["fleetd", "load", "--disk-alert", "90", "imac"]);
        match cli.command {
            Command::Load {
                cmd,
                host,
                overrides,
            } => {
                assert_eq!(cmd, None);
                assert_eq!(host.as_deref(), Some("imac"));
                assert_eq!(overrides.disk_alert, Some(90.0));
            }
            other => panic!("load host parsed as {other:?}"),
        }
    }

    #[test]
    fn missing_required_args_are_clean_errors() {
        // seat with no subcommand: clap prints the command list itself
        // (DisplayHelpOnMissingArgumentOrSubcommand), not a usage: string
        let e = Cli::try_parse_from(["fleetd", "seat"]).err().expect("no subcommand must error");
        assert!(
            matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ),
            "got {:?}",
            e.kind()
        );
        // review pass without --evidence is an error before any ledger open
        let e = Cli::try_parse_from(["fleetd", "review", "pass", "7"])
            .err()
            .expect("missing --evidence must error");
        assert!(matches!(e.kind(), clap::error::ErrorKind::MissingRequiredArgument));
        // a non-number id never reaches the ledger
        assert!(Cli::try_parse_from(["fleetd", "review", "pass", "abc"]).is_err());
    }
}
