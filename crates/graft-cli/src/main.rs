use std::{
    io::{IsTerminal, Read, Write},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
};

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use graft::{
    core::{LogId, SegmentId, VolumeId},
    repo::Repository,
};
use graft_sdk::{
    AbortMergeOptions, ApplyMergeOptions, ContinueMergeOptions, ListMergeConflictsOptions,
    ListMergePathsOptions, MergePathFilter, MergePathResult, MergeVersion, PlanMergeOptions,
    ReadMergeVersionOptions, RepositorySession, ResolveMergeRowOptions, SetMergePathResultOptions,
    WriteAndStageTextResultOptions, read_persisted_status_snapshot,
};
use graft_sqlite::repo_service::{RepositoryCommand, RepositoryDiffMode, RepositoryDiffOptions};
use rusqlite::{Batch, Connection, fallible_iterator::FallibleIterator, types::ValueRef};
use serde_json::Value;

#[cfg(not(target_arch = "wasm32"))]
mod upgrade;

#[cfg(not(target_arch = "wasm32"))]
mod webui;

#[cfg(all(feature = "e2ee", any(unix, windows)))]
mod encrypted;

#[derive(Subcommand)]
enum Command {
    /// Open the local React worktree viewer in your browser.
    #[cfg(not(target_arch = "wasm32"))]
    Ui(webui::UiArgs),
    /// Use an explicitly pinned encrypted HTTP remote (session-only unlock).
    #[cfg(all(feature = "e2ee", any(unix, windows)))]
    E2ee(encrypted::EncryptedArgs),
    /// Generate an internal test identifier
    Id {
        /// Identifier kind to generate
        #[arg(value_enum)]
        kind: IdKind,
    },

    /// Upgrade the graft CLI to the latest stable release
    Upgrade,

    /// Replace a running Windows executable after its parent process exits.
    #[command(name = "_upgrade-replace", hide = true)]
    UpgradeReplace {
        #[arg(long, hide = true)]
        source: PathBuf,

        #[arg(long, hide = true)]
        destination: PathBuf,
    },

    /// Show repository history
    Log {
        /// Emit JSON history with current repository state
        #[arg(long)]
        json: bool,

        /// Return at most this many commits
        #[arg(long)]
        limit: Option<usize>,

        /// Continue after this exact commit id from the previous page
        #[arg(long, requires = "limit")]
        after: Option<String>,
    },

    /// Initialize a .graft repository in the current worktree
    Init(InitArgs),

    /// Execute SQL against a physical `SQLite` worktree database
    Sql {
        /// SQL to execute. Reads SQL from stdin when omitted.
        #[arg(
            value_name = "SQL",
            num_args = 0..,
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        sql: Vec<String>,
    },

    /// Move one path inside the browser worktree
    #[command(name = "browser-move", hide = true)]
    BrowserMove {
        source: PathBuf,
        destination: PathBuf,
    },

    /// Clone a remote Graft repository into the database path worktree
    Clone {
        /// Emit JSON clone output with current repository state
        #[arg(long)]
        json: bool,

        /// Branch to clone. Defaults to remote HEAD, then main.
        #[arg(short = 'b', long = "branch", conflicts_with = "branch")]
        branch_option: Option<String>,

        #[arg(
            help = "Remote URI: https://host/org/repo (or graft+https://host/org/repo), graft+http://host/org/repo for local use, memory, fs://, s3://, or s3_compatible://"
        )]
        remote: String,

        /// Optional branch to clone. Defaults to remote HEAD, then main.
        branch: Option<String>,
    },

    /// Show repository status
    Status {
        /// Emit JSON status
        #[arg(long)]
        json: bool,

        /// Filter changed paths by kind
        #[arg(long, value_enum)]
        kind: Option<PathKind>,
    },

    /// Audit repository artifact payloads
    Audit(AuditArgs),

    /// Prune unreachable `SQLite` storage from the repository
    Gc(StorageGcArgs),

    /// List repository path inventory
    LsFiles {
        /// Emit JSON path inventory
        #[arg(long)]
        json: bool,

        /// Show raw index stages, including unmerged conflict entries
        #[arg(short = 's', long, conflicts_with_all = ["details", "others"])]
        stage: bool,

        /// Include artifact object ids, content hashes, and local payload presence
        #[arg(long, conflicts_with = "others")]
        details: bool,

        /// List untracked worktree paths that can be added
        #[arg(long)]
        others: bool,

        /// Filter paths by kind
        #[arg(long, value_enum)]
        kind: Option<PathKind>,
    },

    /// Manage external payload cache
    #[command(alias = "lfs")]
    Payload {
        #[command(subcommand)]
        command: PayloadCommand,
    },

    /// Get or set repository configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Stage a database snapshot
    Add(AddArgs),

    /// Stage removal of a database path
    Rm(RmArgs),

    /// Create a Graft commit for the database path
    Commit {
        /// Emit JSON commit output with current repository state
        #[arg(long)]
        json: bool,

        /// Commit message
        #[arg(short, long)]
        message: String,
    },

    /// Compare repository revisions, staged changes, the worktree, or two `SQLite` files
    Diff {
        /// Compare two physical `SQLite` files without using a Graft repository
        #[arg(
            long,
            conflicts_with_all = ["staged", "kind", "content", "root", "path"]
        )]
        no_index: bool,

        /// Emit row-level changes for modified `SQLite` database snapshots
        #[arg(long)]
        rows: bool,

        /// Emit staged diff instead of worktree diff
        #[arg(long, alias = "cached")]
        staged: bool,

        /// Filter changed paths by kind
        #[arg(long, value_enum)]
        kind: Option<PathKind>,

        /// Include bounded UTF-8 or Base64 content for one changed artifact path
        #[arg(long, requires = "json", conflicts_with_all = ["rows", "staged"])]
        content: bool,

        /// Maximum content bytes to read from each side
        #[arg(long, requires = "content")]
        max_content_bytes: Option<NonZeroU64>,

        /// Compare the empty tree to this target revision
        #[arg(long, value_name = "TO", conflicts_with = "staged")]
        root: Option<String>,

        /// Source revision, for example HEAD~1
        from: Option<String>,

        /// Target revision, for example HEAD
        to: Option<String>,

        /// Optional repository-relative path
        path: Option<PathBuf>,

        /// Emit JSON diff
        #[arg(long)]
        json: bool,
    },

    /// Create, apply, or inspect repository-independent `SQLite` deltas
    Delta {
        #[command(subcommand)]
        command: DeltaCommand,
    },

    /// Show a repository revision
    Show {
        /// Revision, for example HEAD or HEAD~1
        rev: String,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },

    /// Checkout a revision, or restore a path from a revision
    Checkout {
        /// Emit JSON checkout output with current repository state
        #[arg(long)]
        json: bool,

        /// Discard staged and unstaged changes before checking out a revision
        #[arg(short = 'f', long, conflicts_with = "path")]
        force: bool,

        /// Revision, for example HEAD~1
        rev: String,

        /// Optional repository-relative path to restore from the revision
        path: Option<PathBuf>,
    },

    /// Restore worktree paths from the index or a revision
    ///
    /// Multi-path restores preflight known path and payload failures before changing files or the
    /// index. They are not cross-path transactions: an unexpected operating-system I/O failure
    /// after apply begins can leave a subset of worktree paths, staged entries, or restore-status
    /// metadata updated. Correct the failure and rerun the same restore command.
    Restore {
        /// Emit JSON restore output with current repository state
        #[arg(long)]
        json: bool,

        /// Restore from this revision instead of the staged index
        #[arg(short = 's', long)]
        source: Option<String>,

        /// Fail unless HEAD still equals this full object id
        #[arg(long, value_name = "OID")]
        expected_head: Option<String>,

        /// Fail if staged or tracked worktree changes are present
        #[arg(long)]
        require_clean: bool,

        /// Restore the staged index entry from HEAD instead of touching the worktree
        #[arg(long, alias = "cached")]
        staged: bool,

        /// Restore all staged index entries
        #[arg(long, conflicts_with = "path", requires = "staged")]
        all: bool,

        /// When restoring all staged entries, filter paths by kind
        #[arg(long, value_enum, requires = "all")]
        kind: Option<PathKind>,

        /// Repository-relative `SQLite` database path to restore
        #[arg(required_unless_present = "all")]
        path: Option<PathBuf>,
    },

    /// Export a Graft database snapshot as a physical `SQLite` file
    Export(ExportArgs),

    /// Reset the current branch to a repository revision
    Reset {
        /// Emit JSON reset output with current repository state
        #[arg(long)]
        json: bool,

        /// Leave working tree and staged state in place
        #[arg(long, conflicts_with_all = ["mixed", "hard"])]
        soft: bool,

        /// Reset staged state but leave the database contents in place
        #[arg(long, conflicts_with_all = ["soft", "hard"])]
        mixed: bool,

        /// Reset staged state and materialize the target revision
        #[arg(long, conflicts_with_all = ["soft", "mixed"])]
        hard: bool,

        /// Revision, for example HEAD~1
        rev: String,
    },

    /// List branches or create a branch
    Branch {
        /// Emit JSON branch output with current repository state
        #[arg(long)]
        json: bool,

        /// Delete the named branch if it is fully merged
        #[arg(short = 'd', long, conflicts_with_all = ["force_delete", "remote", "all"])]
        delete: bool,

        /// Force-delete the named branch
        #[arg(short = 'D', long = "force-delete", conflicts_with_all = ["delete", "remote", "all"])]
        force_delete: bool,

        /// Rename a branch, or the current branch when only a new name is provided
        #[arg(short = 'm', long = "move", conflicts_with_all = ["delete", "force_delete", "force_move", "set_upstream_to", "unset_upstream", "remote", "all"])]
        move_branch: bool,

        /// Force-rename a branch, replacing the destination if it exists
        #[arg(short = 'M', long = "force-move", conflicts_with_all = ["delete", "force_delete", "move_branch", "set_upstream_to", "unset_upstream", "remote", "all"])]
        force_move: bool,

        /// Set the branch upstream, for example origin/main
        #[arg(short = 'u', long = "set-upstream-to", conflicts_with_all = ["delete", "force_delete", "move_branch", "force_move", "unset_upstream", "remote", "all"])]
        set_upstream_to: Option<String>,

        /// Unset the branch upstream
        #[arg(long, conflicts_with_all = ["delete", "force_delete", "move_branch", "force_move", "set_upstream_to", "remote", "all"])]
        unset_upstream: bool,

        /// List remote-tracking branches
        #[arg(short = 'r', long, conflicts_with_all = ["delete", "force_delete", "move_branch", "force_move", "set_upstream_to", "unset_upstream", "all"])]
        remote: bool,

        /// List local and remote-tracking branches
        #[arg(short = 'a', long, conflicts_with_all = ["delete", "force_delete", "move_branch", "force_move", "set_upstream_to", "unset_upstream", "remote"])]
        all: bool,

        /// Branch name to create, delete, or configure
        name: Option<String>,

        /// Optional start point when creating a branch
        start_point: Option<String>,
    },

    /// List, create, or delete tags
    Tag {
        /// Emit JSON tag output with current repository state
        #[arg(long)]
        json: bool,

        /// List tags explicitly
        #[arg(short = 'l', long, conflicts_with_all = ["delete", "annotated", "message"])]
        list: bool,

        /// Delete the named tag
        #[arg(short = 'd', long, conflicts_with = "list")]
        delete: bool,

        /// Create an annotated tag object
        #[arg(short = 'a', long, conflicts_with_all = ["delete", "list"])]
        annotated: bool,

        /// Annotated tag message
        #[arg(short = 'm', long, conflicts_with_all = ["delete", "list"])]
        message: Option<String>,

        /// Tag name to create or delete
        name: Option<String>,

        /// Optional revision to tag; defaults to HEAD
        rev: Option<String>,
    },

    /// Switch branches
    Switch {
        /// Emit JSON switch output with current repository state
        #[arg(long)]
        json: bool,

        /// Create the branch before switching
        #[arg(short = 'c', long)]
        create: bool,

        /// Discard staged and unstaged changes before switching
        #[arg(short = 'f', long)]
        force: bool,

        /// Branch name
        branch: String,

        /// Optional start point when creating a branch
        start_point: Option<String>,
    },

    /// Merge a revision into the current branch
    Merge {
        /// Emit JSON merge output with current repository state
        #[arg(long)]
        json: bool,

        /// Abort the in-progress merge
        #[arg(long, conflicts_with = "continue_merge")]
        abort: bool,

        /// Commit the resolved in-progress merge
        #[arg(long = "continue", conflicts_with = "abort")]
        continue_merge: bool,

        /// Merge commit message for --continue
        #[arg(short, long, requires = "continue_merge")]
        message: Option<String>,

        /// Revision, branch, or remote-tracking branch to merge
        rev: Option<String>,
    },

    /// Show unresolved merge conflicts
    Conflicts(ConflictsArgs),

    /// Run the contract-shaped merge operations used by the browser adapter
    #[command(name = "merge-api", hide = true)]
    MergeApi {
        #[command(subcommand)]
        command: MergeApiCommand,
    },

    /// Resolve a database conflict using one side
    #[command(group(
        ArgGroup::new("resolve_side")
            .args(["ours", "theirs", "manual"])
            .required(true)
            .multiple(false)
    ))]
    Resolve {
        /// Emit JSON conflict resolution output with current repository state
        #[arg(long)]
        json: bool,

        /// Resolve using the current branch side
        #[arg(long)]
        ours: bool,

        /// Resolve using the merged-in branch side
        #[arg(long)]
        theirs: bool,

        /// Mark a conflict resolved after manual edits
        #[arg(long)]
        manual: bool,

        /// Resolve one row conflict by table name and rowid or JSON primary-key object
        #[arg(long, num_args = 2, value_names = ["TABLE", "IDENTITY"])]
        row: Option<Vec<String>>,

        /// Optional repository-relative path; defaults to the database path
        path: Option<PathBuf>,
    },

    /// Manage remotes
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },

    /// List refs advertised by a remote
    LsRemote {
        /// Emit JSON remote refs with current repository state
        #[arg(long)]
        json: bool,

        /// Remote name, for example origin
        remote: String,
    },

    /// Fetch remote branches
    Fetch(RemoteSyncArgs),

    /// Pull a remote branch by fast-forwarding or staging a merge
    Pull(RemoteBranchArgs),

    /// Push local branches to a remote
    Push(RemotePushArgs),
}

#[derive(Subcommand)]
enum MergeApiCommand {
    /// Compute a merge plan without changing the repository
    Plan {
        revision: String,
        #[arg(long)]
        expected_head: Option<String>,
    },
    /// Apply a previously returned plan token
    Apply {
        revision: String,
        #[arg(long)]
        expected_head: Option<String>,
        #[arg(long)]
        plan_token: String,
    },
    /// Read the durable merge state
    Status,
    /// List merge paths using the durable state token
    Paths {
        #[arg(long, default_value = "all")]
        filter: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        state_token: String,
    },
    /// List structured conflicts for one merge path
    Conflicts {
        path: PathBuf,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        state_token: String,
    },
    /// Read one of base/ours/theirs/result for a merge path
    Version {
        path: PathBuf,
        #[arg(value_enum)]
        version: MergeApiVersion,
        #[arg(long, default_value_t = 8 * 1024 * 1024)]
        max_bytes: u64,
        #[arg(long)]
        state_token: String,
    },
    /// Select ours or theirs for a whole conflicted path
    Path {
        path: PathBuf,
        #[arg(value_enum)]
        result: MergeApiResult,
        #[arg(long)]
        state_token: String,
    },
    /// Select ours or theirs for one `SQLite` row conflict
    Row {
        path: PathBuf,
        table: String,
        identity: String,
        #[arg(value_enum)]
        result: MergeApiResult,
        #[arg(long)]
        state_token: String,
    },
    /// Write and stage an edited text result
    Text {
        path: PathBuf,
        #[arg(long)]
        content: String,
        #[arg(long)]
        state_token: String,
    },
    /// Commit the resolved merge
    Continue {
        #[arg(short, long)]
        message: String,
        #[arg(long)]
        state_token: String,
    },
    /// Abort the merge and restore the original head
    Abort {
        #[arg(long)]
        state_token: String,
    },
}

#[derive(Subcommand)]
enum DeltaCommand {
    /// Create a delta from one physical `SQLite` database to another
    Create(DeltaCreateArgs),
    /// Apply a delta to its exact base and materialize a new `SQLite` database
    Apply(DeltaApplyArgs),
    /// Validate and describe a delta without applying it
    Inspect(DeltaInspectArgs),
}

#[derive(Args)]
struct DeltaCreateArgs {
    /// Base physical `SQLite` database
    #[arg(long, value_name = "PATH")]
    base: PathBuf,
    /// Target physical `SQLite` database
    #[arg(long, value_name = "PATH")]
    target: PathBuf,
    /// New delta file to create; existing files are never overwritten
    #[arg(long, value_name = "PATH")]
    output: PathBuf,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct DeltaApplyArgs {
    /// Exact base physical `SQLite` database
    #[arg(long, value_name = "PATH")]
    base: PathBuf,
    /// Delta file to apply
    #[arg(long, value_name = "PATH")]
    delta: PathBuf,
    /// New target database to create; existing files are never overwritten
    #[arg(long, value_name = "PATH")]
    output: PathBuf,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct DeltaInspectArgs {
    /// Delta file to validate and inspect
    #[arg(value_name = "PATH")]
    delta: PathBuf,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum MergeApiVersion {
    Base,
    Ours,
    Theirs,
    Result,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum MergeApiResult {
    Ours,
    Theirs,
}

#[derive(Clone, Copy, ValueEnum)]
enum IdKind {
    Vid,
    Log,
    Sid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum PathKind {
    #[value(
        name = "sqlite_database",
        alias = "sqlite-database",
        alias = "sqlite_database",
        alias = "sqlite",
        alias = "database",
        alias = "db"
    )]
    SqliteDatabase,
    #[value(name = "text_file", alias = "text-file", alias = "text")]
    TextFile,
    #[value(name = "binary_file", alias = "binary-file", alias = "binary")]
    BinaryFile,
}

#[derive(Args)]
struct InitArgs {
    /// Emit JSON init output with repository metadata
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct AddArgs {
    /// Emit JSON staging output with current repository state
    #[arg(long)]
    json: bool,

    /// Stage all unstaged worktree changes
    #[arg(short = 'A', long, conflicts_with_all = ["force", "path"])]
    all: bool,

    /// When staging all changes, filter paths by kind
    #[arg(long, value_enum, requires = "all")]
    kind: Option<PathKind>,

    /// Add an ignored path anyway
    #[arg(short, long)]
    force: bool,

    /// Optional repository-relative path to stage
    path: Option<PathBuf>,
}

#[derive(Args)]
struct AuditArgs {
    /// Emit JSON audit output
    #[arg(long)]
    json: bool,

    /// Fetch missing artifact objects and external payloads from a remote
    #[arg(long)]
    repair: bool,

    /// Remote name to use with --repair. Defaults to the current upstream remote, then origin.
    #[arg(requires = "repair")]
    remote: Option<String>,
}

#[derive(Args)]
struct StorageGcArgs {
    /// Emit JSON garbage-collection output
    #[arg(long)]
    json: bool,

    /// Preview unreachable storage without deleting it
    #[arg(long, conflicts_with = "force")]
    dry_run: bool,

    /// Delete unreachable storage and compact Fjall
    #[arg(long, conflicts_with = "dry_run")]
    force: bool,
}

#[derive(Args)]
struct RmArgs {
    /// Emit JSON remove output with current repository state
    #[arg(long)]
    json: bool,

    /// Remove from the index while keeping the worktree file
    #[arg(long)]
    cached: bool,

    /// Optional repository-relative `SQLite` database path to remove
    path: Option<PathBuf>,
}

#[derive(Args)]
struct ConflictsArgs {
    /// Emit JSON conflict details
    #[arg(long)]
    json: bool,

    /// Database path
    db: Option<PathBuf>,
}

#[derive(Args)]
struct ExportArgs {
    /// Emit JSON export output with current repository state
    #[arg(long)]
    json: bool,

    /// Restore from this revision instead of exporting the current worktree Volume
    #[arg(short = 's', long)]
    source: Option<String>,

    /// Output path for the physical `SQLite` database file
    #[arg(short, long)]
    output: PathBuf,

    /// Repository-relative `SQLite` database path to export when `--db` is not supplied.
    path: Option<PathBuf>,
}

#[derive(Subcommand)]
enum RemoteCommand {
    /// Add a named remote
    Add {
        /// Emit JSON remote mutation with current repository state
        #[arg(long)]
        json: bool,

        /// Remote name, for example origin
        name: String,

        #[arg(
            help = "Remote URI: https://host/org/repo (or graft+https://host/org/repo), graft+http://host/org/repo for local use, memory, fs://, s3://, or s3_compatible://"
        )]
        uri: String,
    },

    /// List configured remotes
    #[command(alias = "ls")]
    List {
        /// Emit JSON remote list with current repository state
        #[arg(long)]
        json: bool,
    },

    /// Remove a named remote
    #[command(alias = "rm")]
    Remove {
        /// Emit JSON remote mutation with current repository state
        #[arg(long)]
        json: bool,

        /// Remote name, for example origin
        name: String,
    },

    /// Rename a configured remote
    #[command(alias = "mv")]
    Rename {
        /// Emit JSON remote mutation with current repository state
        #[arg(long)]
        json: bool,

        /// Existing remote name
        old: String,

        /// New remote name
        new: String,
    },

    /// Print the configured remote URL
    GetUrl {
        /// Emit JSON remote entry with current repository state
        #[arg(long)]
        json: bool,

        /// Remote name, for example origin
        name: String,
    },

    /// Change the configured remote URL
    SetUrl {
        /// Emit JSON remote mutation with current repository state
        #[arg(long)]
        json: bool,

        /// Remote name, for example origin
        name: String,

        #[arg(
            help = "Remote URI: https://host/org/repo (or graft+https://host/org/repo), graft+http://host/org/repo for local use, memory, fs://, s3://, or s3_compatible://"
        )]
        uri: String,
    },

    /// Delete stale remote-tracking branches for a remote
    Prune {
        /// Emit JSON prune result with current repository state
        #[arg(long)]
        json: bool,

        /// Remote name, for example origin
        name: String,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print a repository config value
    Get {
        /// Emit JSON config entry with current repository state
        #[arg(long)]
        json: bool,

        /// Repository config key, for example `files.inline_text_threshold`
        key: String,
    },

    /// List repository config values
    List {
        /// Emit JSON config entries
        #[arg(long)]
        json: bool,
    },

    /// Update a repository config value
    Set {
        /// Emit JSON config mutation with current repository state
        #[arg(long)]
        json: bool,

        /// Repository config key, for example `files.inline_text_threshold`
        key: String,

        /// Repository config value, for example 8 MB
        #[arg(num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
        value: Vec<String>,
    },

    /// Clear a repository config value or reset it to its default
    Unset {
        /// Emit JSON config mutation with current repository state
        #[arg(long)]
        json: bool,

        /// Repository config key, for example `merge.semantic_keys.documents`
        key: String,
    },
}

#[derive(Subcommand)]
enum PayloadCommand {
    /// Fetch external payloads for a revision
    Fetch(PayloadFetchArgs),

    /// Show external payload cache status for a revision
    Status(PayloadStatusArgs),

    /// Prune unreferenced local external payloads
    Prune(PayloadPruneArgs),
}

#[derive(Args)]
struct PayloadFetchArgs {
    /// Emit JSON fetch output with current repository state
    #[arg(long)]
    json: bool,

    /// Remote to fetch payloads from. Defaults to the current upstream remote, then origin.
    #[arg(long)]
    remote: Option<String>,

    /// Revision whose external payloads should be present. Defaults to HEAD.
    #[arg(allow_hyphen_values = true)]
    rev: Option<String>,
}

#[derive(Args)]
struct PayloadStatusArgs {
    /// Emit JSON status output with current repository state
    #[arg(long)]
    json: bool,

    /// Revision whose external payloads should be inspected. Defaults to HEAD.
    #[arg(allow_hyphen_values = true)]
    rev: Option<String>,
}

#[derive(Args)]
struct PayloadPruneArgs {
    /// Emit JSON prune output with current repository state
    #[arg(long)]
    json: bool,

    /// Preview unreferenced payloads without deleting them
    #[arg(long, conflicts_with = "force")]
    dry_run: bool,

    /// Delete unreferenced payloads
    #[arg(long, conflicts_with = "dry_run")]
    force: bool,
}

#[derive(Args)]
struct RemoteSyncArgs {
    /// Emit JSON fetch output with current repository state
    #[arg(long)]
    json: bool,

    /// Fetch all branches for the remote
    #[arg(long, conflicts_with = "branch")]
    all: bool,

    /// Remote name. Defaults to origin.
    remote: Option<String>,

    /// Branch name or refspec. Defaults to the current branch.
    branch: Option<String>,
}

#[derive(Args)]
struct RemotePushArgs {
    /// Emit JSON push output with current repository state
    #[arg(long)]
    json: bool,

    /// Push all branches for the remote
    #[arg(long, conflicts_with = "branch")]
    all: bool,

    /// Allow overwriting a non-fast-forward remote ref
    #[arg(long, short = 'f')]
    force: bool,

    /// Remote name. Defaults to origin.
    remote: Option<String>,

    /// Branch name or refspec. Defaults to the current branch.
    branch: Option<String>,
}

#[derive(Args)]
struct RemoteBranchArgs {
    /// Emit JSON pull output with current repository state
    #[arg(long)]
    json: bool,

    /// Remote name. Defaults to origin.
    remote: Option<String>,

    /// Branch name or refspec. Defaults to the current branch.
    branch: Option<String>,
}

#[derive(Parser)]
#[command(version, about, long_about = None)]
#[command(propagate_version = true)]
struct Cli {
    /// Browser shell working directory.
    #[cfg(target_arch = "wasm32")]
    #[arg(
        long,
        global = true,
        hide = true,
        value_name = "PATH",
        default_value = "/"
    )]
    browser_cwd: PathBuf,

    /// Database path used for SQLite-specific commands.
    #[arg(long, global = true, value_name = "PATH")]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

fn main() -> Result<()> {
    #[cfg(not(target_arch = "wasm32"))]
    let cli = Cli::parse_from(webui::arguments());
    #[cfg(target_arch = "wasm32")]
    let cli = Cli::parse();
    #[cfg(target_arch = "wasm32")]
    enter_browser_worktree(&cli.browser_cwd)?;
    run_cli(cli)
}

#[cfg(target_arch = "wasm32")]
fn enter_browser_worktree(worktree: &Path) -> Result<()> {
    if !worktree.is_absolute() {
        bail!("browser working directory must be absolute");
    }
    std::env::set_current_dir(worktree).context("failed to enter browser worktree")?;
    Ok(())
}

#[cfg(all(target_arch = "wasm32", target_os = "emscripten"))]
#[unsafe(no_mangle)]
extern "C" fn wasmfs_create_root_dir() -> *mut std::ffi::c_void {
    unsafe extern "C" {
        fn wasmfs_create_opfs_backend() -> *mut std::ffi::c_void;
    }

    // Graft canonicalizes repository paths. Making OPFS the WasmFS root keeps
    // those absolute paths on the persistent backend instead of escaping a
    // child mount when its root is canonicalized to `/`.
    unsafe { wasmfs_create_opfs_backend() }
}

#[cfg(all(target_arch = "wasm32", target_os = "emscripten"))]
#[unsafe(no_mangle)]
extern "C" fn wasmfs_before_preload() {
    unsafe extern "C" {
        fn wasmfs_create_memory_backend() -> *mut std::ffi::c_void;
        fn wasmfs_create_directory(
            path: *const std::ffi::c_char,
            mode: u32,
            backend: *mut std::ffi::c_void,
        ) -> std::ffi::c_int;
    }

    // Replacing WasmFS's default in-memory root with OPFS also replaces its
    // default `/tmp`. Mount a volatile memory backend there so tempfile users
    // do not leak scratch databases into the persistent browser worktree.
    let backend = unsafe { wasmfs_create_memory_backend() };
    let result = unsafe { wasmfs_create_directory(c"/tmp".as_ptr(), 0o777, backend) };
    assert_eq!(result, 0, "failed to mount browser temporary directory");
}

fn run_cli(cli: Cli) -> Result<()> {
    run_command(cli.command, cli.db.as_deref())
}

fn run_command(command: Command, db_override: Option<&Path>) -> Result<()> {
    validate_command_repo_paths(&command)?;
    match command {
        #[cfg(not(target_arch = "wasm32"))]
        Command::Ui(args) => webui::run(args)?,
        #[cfg(all(feature = "e2ee", any(unix, windows)))]
        Command::E2ee(args) => {
            if db_override.is_some() {
                bail!("e2ee commands use --worktree instead of --db");
            }
            match encrypted::run(args) {
                Ok(value) => println!("{}", serde_json::to_string(&value)?),
                Err(error) => {
                    println!(
                        "{}",
                        serde_json::to_string(&encrypted::error_output(&error))?
                    );
                    bail!("encrypted command failed");
                }
            }
        }
        Command::Id { kind } => match kind {
            IdKind::Vid => println!("{}", VolumeId::random()),
            IdKind::Log => println!("{}", LogId::random()),
            IdKind::Sid => println!("{}", SegmentId::random()),
        },
        Command::Upgrade => {
            #[cfg(not(target_arch = "wasm32"))]
            upgrade::run()?;
            #[cfg(target_arch = "wasm32")]
            bail!("graft upgrade is only available in the native CLI");
        }
        Command::UpgradeReplace { source, destination } => {
            #[cfg(windows)]
            upgrade::replace_after_parent_exit(&source, &destination)?;
            #[cfg(not(windows))]
            {
                let _ = (source, destination);
                bail!("internal upgrade replacement is only available on Windows");
            }
        }
        Command::Log { json, limit, after } => {
            if limit == Some(0) {
                bail!("log --limit must be greater than zero");
            }
            if !json && (limit.is_some() || after.is_some()) {
                bail!("log pagination requires --json");
            }
            let cmd = RepositoryCommand::log(limit, after).with_json(json);
            let output = run_repository_metadata_command(db_override, cmd)?;
            if json {
                print_output(output);
            } else {
                print_log_output(output)?;
            }
        }
        Command::Init(args) => {
            print_output(run_repo_init(args.json)?);
        }
        Command::Sql { sql } => print_output(run_sql(db_override, &sql)?),
        Command::BrowserMove { source, destination } => {
            run_browser_move(&source, &destination)?;
        }
        Command::Clone { json, branch_option, remote, branch } => {
            let branch = branch_option.or(branch);
            let db = resolve_clone_workspace_session(db_override)?;
            let cmd = RepositoryCommand::clone_url(&remote, branch)?.with_json(json);
            print_output(graft_sqlite::repo_service::execute_repository_command(
                &db, cmd,
            )?);
        }
        Command::Status { json, kind } => {
            print_output(run_repository_status_command(db_override, json, kind)?);
        }
        Command::Audit(args) => {
            let cmd = RepositoryCommand::audit(args.repair, args.remote).with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Gc(args) => {
            let cmd = RepositoryCommand::gc(args.dry_run).with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::LsFiles { json, stage, details, others, kind } => {
            let cmd =
                RepositoryCommand::ls_files(stage, details, others, kind.map(path_kind_to_repo))
                    .with_json(json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Payload { command } => {
            let cmd = match command {
                PayloadCommand::Fetch(a) => {
                    RepositoryCommand::payload_fetch(a.remote, a.rev).with_json(a.json)
                }
                PayloadCommand::Status(a) => {
                    RepositoryCommand::payload_status(a.rev).with_json(a.json)
                }
                PayloadCommand::Prune(a) => {
                    RepositoryCommand::payload_prune(a.dry_run).with_json(a.json)
                }
            };
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Config { command } => {
            let cmd = match command {
                ConfigCommand::Get { json, key } => {
                    RepositoryCommand::config_get(key).with_json(json)
                }
                ConfigCommand::List { json } => {
                    RepositoryCommand::config_list(true).with_json(json)
                }
                ConfigCommand::Set { json, key, value } => {
                    if value.is_empty() {
                        bail!("config set requires a value");
                    }
                    RepositoryCommand::config_set(key, value.join(" ")).with_json(json)
                }
                ConfigCommand::Unset { json, key } => {
                    RepositoryCommand::config_unset(key).with_json(json)
                }
            };
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Add(args) => {
            if db_override.is_none() && !args.all && args.path.is_none() {
                bail!("add requires a path, --all, or --db <path>");
            }
            let path = args.path.or_else(|| db_override.map(Path::to_path_buf));
            let cmd = RepositoryCommand::add_cli(
                args.all,
                args.force,
                args.kind.map(path_kind_to_repo),
                if args.all { None } else { path },
            )
            .with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Rm(args) => {
            if db_override.is_none() && args.path.is_none() {
                bail!("rm requires a path or --db <path>");
            }
            let path = args.path.or_else(|| db_override.map(Path::to_path_buf));
            let cmd = RepositoryCommand::remove_cli(args.cached, path).with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Commit { json, message } => {
            let cmd = RepositoryCommand::commit(message).with_json(json);
            let output = run_repo_cmd(db_override, None, cmd).map_err(clean_commit_error)?;
            print_output(output);
        }
        Command::Diff {
            no_index,
            rows,
            staged,
            kind,
            content,
            max_content_bytes,
            root,
            from,
            to,
            path,
            json,
        } => {
            if no_index {
                if db_override.is_some() {
                    bail!("diff --no-index cannot be combined with --db");
                }
                let from = from
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("diff --no-index requires two SQLite files"))?;
                let to = to
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("diff --no-index requires two SQLite files"))?;
                let diff = graft_sqlite::diff_sqlite_files(
                    Path::new(from),
                    Path::new(to),
                    graft_sqlite::SqliteFileDiffOptions { rows },
                )?;
                let output = if json {
                    serde_json::to_string(&diff.to_json())?
                } else {
                    diff.to_report()?
                };
                print_output(Some(output));
                return Ok(());
            }
            let cmd = build_diff_command(
                rows,
                staged,
                kind,
                content,
                max_content_bytes,
                root,
                from,
                to,
                path,
                json,
            )?;
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Delta { command } => {
            if db_override.is_some() {
                bail!("delta commands cannot be combined with --db");
            }
            print_output(Some(run_delta_command(command)?));
        }
        Command::Show { rev, json } => {
            print_output(run_repo_cmd(
                db_override,
                None,
                RepositoryCommand::show(rev).with_json(json),
            )?);
        }
        Command::Checkout { json, force, rev, path } => {
            let path = path.map(|p| p.display().to_string());
            let cmd = RepositoryCommand::checkout(rev, force, path).with_json(json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Restore {
            json,
            source,
            expected_head,
            require_clean,
            staged,
            all,
            kind,
            path,
        } => {
            let cmd = RepositoryCommand::restore_cli(
                source,
                expected_head,
                require_clean,
                staged,
                all,
                kind.map(path_kind_to_repo),
                path,
            )
            .with_json(json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Export(args) => {
            if db_override.is_none() && args.path.is_none() {
                bail!("export requires a database path or --db <path>");
            }
            let path = args
                .path
                .clone()
                .or_else(|| db_override.map(Path::to_path_buf));
            let cmd =
                RepositoryCommand::export(args.source, args.output, path).with_json(args.json);
            print_output(run_repo_cmd(db_override, args.path.as_deref(), cmd)?);
        }
        Command::Reset { json, soft, mixed: _, hard, rev } => {
            let mode = if soft {
                graft::repo::ResetMode::Soft
            } else if hard {
                graft::repo::ResetMode::Hard
            } else {
                graft::repo::ResetMode::Mixed
            };
            print_output(run_repo_cmd(
                db_override,
                None,
                RepositoryCommand::reset(rev, mode).with_json(json),
            )?);
        }
        Command::Branch {
            json,
            delete,
            force_delete,
            move_branch,
            force_move,
            set_upstream_to,
            unset_upstream,
            remote,
            all,
            name,
            start_point,
        } => {
            let cmd = if delete || force_delete {
                let Some(name) = name else {
                    bail!("branch delete requires a branch name");
                };
                if start_point.is_some() {
                    bail!("branch delete accepts only a branch name");
                }
                RepositoryCommand::branch_delete(name, force_delete)
            } else if move_branch || force_move {
                let Some(name) = name else {
                    bail!("branch rename requires a new branch name");
                };
                let (old, new) = match start_point {
                    Some(new) => (Some(name), new),
                    None => (None, name),
                };
                RepositoryCommand::branch_rename(old, new, force_move)
            } else if let Some(upstream) = set_upstream_to {
                if start_point.is_some() {
                    bail!("branch --set-upstream-to accepts at most a branch name");
                }
                RepositoryCommand::branch_upstream_ref(name, &upstream)?
            } else if unset_upstream {
                if start_point.is_some() {
                    bail!("branch --unset-upstream accepts at most a branch name");
                }
                RepositoryCommand::branch_unset_upstream(name)
            } else if remote || all {
                if name.is_some() || start_point.is_some() {
                    bail!("branch -r/-a accepts no branch name or start point");
                }
                RepositoryCommand::branch_list(remote, all)
            } else if let Some(name) = name {
                RepositoryCommand::branch_create(name, start_point)
            } else {
                if start_point.is_some() {
                    bail!("branch list accepts no start point");
                }
                RepositoryCommand::branch_list(false, false)
            };
            print_output(run_repo_cmd(db_override, None, cmd.with_json(json))?);
        }
        Command::Tag {
            json,
            list,
            delete,
            annotated,
            message,
            name,
            rev,
        } => {
            let cmd = if list {
                if name.is_some() || rev.is_some() {
                    bail!("tag --list does not support patterns yet");
                }
                RepositoryCommand::tags(true)
            } else if delete {
                let Some(name) = name else {
                    bail!("tag delete requires a tag name");
                };
                if rev.is_some() {
                    bail!("tag delete accepts only a tag name");
                }
                RepositoryCommand::tag_delete(name)
            } else if let Some(name) = name {
                let msg = if annotated {
                    let Some(m) = message else {
                        bail!("annotated tag requires --message");
                    };
                    let m = m.trim().to_string();
                    if m.is_empty() {
                        bail!("annotated tag message cannot be empty");
                    }
                    Some(m)
                } else {
                    if message.is_some() {
                        bail!("--message requires --annotated");
                    }
                    None
                };
                RepositoryCommand::tag_create(name, rev, msg)
            } else {
                if annotated || message.is_some() {
                    bail!("tag list accepts no annotation flags");
                }
                RepositoryCommand::tags(true)
            };
            print_output(run_repo_cmd(db_override, None, cmd.with_json(json))?);
        }
        Command::Switch { json, create, force, branch, start_point } => {
            if !create && start_point.is_some() {
                bail!("switch accepts a start point only with --create");
            }
            let cmd = if create {
                RepositoryCommand::switch_create(branch, start_point, force)
            } else {
                RepositoryCommand::switch_branch(branch, force)
            };
            print_output(run_repo_cmd(db_override, None, cmd.with_json(json))?);
        }
        Command::Merge {
            json,
            abort,
            continue_merge,
            message,
            rev,
        } => {
            let cmd = if abort {
                RepositoryCommand::merge_abort()
            } else if continue_merge {
                if rev.is_some() {
                    bail!("merge --continue does not accept a revision");
                }
                let Some(message) = message else {
                    bail!("merge --continue requires --message");
                };
                RepositoryCommand::merge_continue(message)
            } else {
                let Some(rev) = rev else {
                    bail!("merge requires a revision unless --abort is used");
                };
                RepositoryCommand::merge(rev)
            };
            print_output(run_repo_cmd(db_override, None, cmd.with_json(json))?);
        }
        Command::Conflicts(args) => {
            print_output(run_repo_cmd(
                db_override,
                args.db.as_deref(),
                RepositoryCommand::conflicts().with_json(args.json),
            )?);
        }
        Command::MergeApi { command } => {
            print_output(Some(run_merge_api(db_override, command)?));
        }
        Command::Resolve { json, ours, theirs, manual, row, path } => {
            let row_pair = match row.as_deref() {
                Some([table, identity]) => Some((table.as_str(), identity.as_str())),
                Some(_) => bail!("resolve --row requires table and row identity"),
                None => None,
            };
            let path = path.or_else(|| db_override.map(Path::to_path_buf));
            let cmd = RepositoryCommand::resolve_cli(ours, theirs, manual, row_pair, path)?
                .with_json(json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Remote { command } => {
            let cmd = match command {
                RemoteCommand::Add { json, name, uri } => {
                    RepositoryCommand::remote_add_url(name, &uri)?.with_json(json)
                }
                RemoteCommand::List { json } => RepositoryCommand::remotes().with_json(json),
                RemoteCommand::Remove { json, name } => {
                    RepositoryCommand::remote_remove(name).with_json(json)
                }
                RemoteCommand::Rename { json, old, new } => {
                    RepositoryCommand::remote_rename(old, new).with_json(json)
                }
                RemoteCommand::GetUrl { json, name } => {
                    RepositoryCommand::remote_get_url(name).with_json(json)
                }
                RemoteCommand::SetUrl { json, name, uri } => {
                    RepositoryCommand::remote_set_url(name, &uri)?.with_json(json)
                }
                RemoteCommand::Prune { json, name } => {
                    RepositoryCommand::remote_prune(name).with_json(json)
                }
            };
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::LsRemote { json, remote } => {
            print_output(run_repo_cmd(
                db_override,
                None,
                RepositoryCommand::ls_remote(remote).with_json(json),
            )?);
        }
        Command::Fetch(args) => {
            if args.all && args.branch.is_some() {
                bail!("--all does not accept a branch");
            }
            let cmd = RepositoryCommand::fetch_cli(args.remote, args.branch, args.all)
                .with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Pull(args) => {
            let cmd =
                RepositoryCommand::pull_cli(args.remote, args.branch, false).with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
        Command::Push(args) => {
            if args.all && args.branch.is_some() {
                bail!("--all does not accept a branch");
            }
            let cmd = RepositoryCommand::push_cli(args.remote, args.branch, args.all, args.force)
                .with_json(args.json);
            print_output(run_repo_cmd(db_override, None, cmd)?);
        }
    }
    Ok(())
}

fn run_delta_command(command: DeltaCommand) -> Result<String> {
    match command {
        DeltaCommand::Create(args) => {
            let metadata =
                graft_sqlite::create_sqlite_page_delta(&args.base, &args.target, &args.output)?;
            if args.json {
                return serde_json::to_string(&serde_json::json!({
                    "operation": "sqlite_delta_create",
                    "base": args.base.to_string_lossy(),
                    "target": args.target.to_string_lossy(),
                    "output": args.output.to_string_lossy(),
                    "delta": metadata,
                }))
                .context("failed to serialize SQLite delta output");
            }
            Ok(format!(
                "Created SQLite delta {}\nBase: {} ({} bytes, {})\nTarget: {} ({} bytes, {})\nChanged pages: {}\nDelta bytes: {}\nSmaller than target: {}",
                args.output.display(),
                args.base.display(),
                metadata.base_bytes,
                metadata.base_sha256,
                args.target.display(),
                metadata.target_bytes,
                metadata.target_sha256,
                metadata.changed_pages,
                metadata.delta_bytes,
                if metadata.beneficial { "yes" } else { "no" },
            ))
        }
        DeltaCommand::Apply(args) => {
            let metadata =
                graft_sqlite::apply_sqlite_page_delta(&args.base, &args.delta, &args.output)?;
            if args.json {
                return serde_json::to_string(&serde_json::json!({
                    "operation": "sqlite_delta_apply",
                    "base": args.base.to_string_lossy(),
                    "delta": args.delta.to_string_lossy(),
                    "output": args.output.to_string_lossy(),
                    "result": metadata,
                }))
                .context("failed to serialize SQLite delta output");
            }
            Ok(format!(
                "Applied SQLite delta {}\nBase: {} ({} bytes, {})\nOutput: {} ({} bytes, {})\nChanged pages: {}",
                args.delta.display(),
                args.base.display(),
                metadata.base_bytes,
                metadata.base_sha256,
                args.output.display(),
                metadata.target_bytes,
                metadata.target_sha256,
                metadata.changed_pages,
            ))
        }
        DeltaCommand::Inspect(args) => {
            let metadata = graft_sqlite::inspect_sqlite_page_delta(&args.delta)?;
            if args.json {
                return serde_json::to_string(&serde_json::json!({
                    "operation": "sqlite_delta_inspect",
                    "delta": args.delta.to_string_lossy(),
                    "metadata": metadata,
                }))
                .context("failed to serialize SQLite delta output");
            }
            Ok(format!(
                "SQLite delta {}\nFormat: {}\nBase: {} bytes ({})\nTarget: {} bytes ({})\nChanged pages: {}\nDelta bytes: {}\nSmaller than target: {}",
                args.delta.display(),
                metadata.format,
                metadata.base_bytes,
                metadata.base_sha256,
                metadata.target_bytes,
                metadata.target_sha256,
                metadata.changed_pages,
                metadata.delta_bytes,
                if metadata.beneficial { "yes" } else { "no" },
            ))
        }
    }
}

fn resolve_repo_target(db_override: Option<&Path>, command_db: Option<&Path>) -> Result<PathBuf> {
    match command_db.or(db_override) {
        Some(path) => resolve_cli_db(Some(path)),
        None => resolve_repo_workspace_session(),
    }
}

fn run_repo_cmd(
    db_override: Option<&Path>,
    command_db: Option<&Path>,
    command: RepositoryCommand,
) -> Result<Option<String>> {
    let db = resolve_repo_target(db_override, command_db)?;
    graft_sqlite::repo_service::execute_repository_command(&db, command)
        .map_err(anyhow::Error::from)
}

fn run_repository_metadata_command(
    db_override: Option<&Path>,
    command: RepositoryCommand,
) -> Result<Option<String>> {
    let target = resolve_repo_target(db_override, None)?;
    graft_sqlite::repo_service::execute_repository_metadata_command(&target, command)
        .map_err(anyhow::Error::from)
}

fn run_repository_status_command(
    db_override: Option<&Path>,
    json: bool,
    kind: Option<PathKind>,
) -> Result<Option<String>> {
    let target = resolve_repo_target(db_override, None)?;
    let command = RepositoryCommand::status(kind.map(path_kind_to_repo)).with_json(json);
    if let Some(snapshot) = read_persisted_status_snapshot(&target)? {
        return graft_sqlite::repo_service::execute_repository_persisted_status_command(
            &target,
            command,
            snapshot.status,
        )
        .map_err(anyhow::Error::from);
    }
    graft_sqlite::repo_service::execute_repository_command(&target, command)
        .map_err(anyhow::Error::from)
}

fn clean_commit_error(err: anyhow::Error) -> anyhow::Error {
    const NO_STAGED_CHANGES: &str = "[graft:commit:no-staged-changes]";
    if err
        .chain()
        .any(|cause| cause.to_string().contains(NO_STAGED_CHANGES))
    {
        anyhow::anyhow!("no changes added to commit")
    } else {
        err
    }
}

fn run_repo_init(json: bool) -> Result<Option<String>> {
    let worktree = std::env::current_dir().context("failed to read current directory")?;
    let repo = Repository::init(&worktree)?;
    if json {
        return Ok(Some(
            serde_json::json!({
                "operation": "init",
                "graft_dir": repo.graft_dir().display().to_string(),
                "worktree": repo.worktree().display().to_string(),
            })
            .to_string(),
        ));
    }
    Ok(Some(format!(
        "Initialized empty Graft repository in {}",
        repo.graft_dir().display()
    )))
}

#[cfg(target_arch = "wasm32")]
fn run_browser_move(source: &Path, destination: &Path) -> Result<()> {
    std::fs::rename(source, destination).with_context(|| {
        format!(
            "failed to move {} to {} inside the browser worktree",
            source.display(),
            destination.display()
        )
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn run_browser_move(_source: &Path, _destination: &Path) -> Result<()> {
    bail!("browser-move is only available in the browser build")
}

fn run_sql(db_override: Option<&Path>, sql_parts: &[String]) -> Result<Option<String>> {
    let sql = if sql_parts.is_empty() {
        let mut sql = String::new();
        std::io::stdin()
            .read_to_string(&mut sql)
            .context("failed to read SQL from stdin")?;
        sql
    } else {
        sql_parts.join(" ")
    };
    let sql = sql.trim();
    if sql.is_empty() {
        bail!("sql command requires SQL on the command line or stdin");
    }

    let db = resolve_cli_db(db_override)?;
    if graft::repo::Repository::discover_for_file(&db).is_err() {
        bail!(
            "not a Graft repository: run `graft init` in the worktree before opening {}",
            db.display()
        );
    }
    execute_sql(&db, sql)
}

fn resolve_cli_db(path: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = path {
        let db = absolute_db_path(path)?;
        ensure_db_parent_exists_in_repo(&db)?;
        return Ok(db);
    }

    bail!("SQLite command requires --db <path>")
}

fn ensure_db_parent_exists_in_repo(db: &Path) -> Result<()> {
    let Some(parent) = db.parent() else {
        return Ok(());
    };
    if parent.exists() {
        return Ok(());
    }

    let mut existing = parent;
    while !existing.exists() {
        let Some(next) = existing.parent() else {
            bail!(
                "database parent directory does not exist: {}",
                parent.display()
            );
        };
        existing = next;
    }

    let repo = Repository::discover(existing).with_context(|| {
        format!(
            "database parent directory does not exist: {}",
            parent.display()
        )
    })?;
    if !db.starts_with(repo.worktree()) {
        bail!(
            "database path {} is outside Graft worktree {}",
            db.display(),
            repo.worktree().display()
        );
    }
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create database parent {}", parent.display()))?;
    Ok(())
}

fn resolve_repo_workspace_session() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let repo = Repository::discover(&cwd)?;
    Ok(repo.graft_dir().to_path_buf())
}

fn resolve_clone_workspace_session(path: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = path {
        return resolve_cli_db(Some(path));
    }
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    Ok(cwd.join(graft::repo::GRAFT_DIR))
}

fn path_kind_to_repo(kind: PathKind) -> graft::repo::RepoTrackedPathKind {
    match kind {
        PathKind::SqliteDatabase => graft::repo::RepoTrackedPathKind::SqliteDatabase,
        PathKind::TextFile => graft::repo::RepoTrackedPathKind::TextFile,
        PathKind::BinaryFile => graft::repo::RepoTrackedPathKind::BinaryFile,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_diff_command(
    rows: bool,
    staged: bool,
    kind: Option<PathKind>,
    content: bool,
    max_content_bytes: Option<NonZeroU64>,
    root: Option<String>,
    from: Option<String>,
    to: Option<String>,
    path: Option<PathBuf>,
    json: bool,
) -> Result<RepositoryCommand> {
    if max_content_bytes.is_some() && !content {
        bail!("--max-content-bytes requires --content");
    }
    let implicit_worktree_content_path =
        content && root.is_none() && from.is_some() && to.is_some() && path.is_none();
    if content
        && (rows
            || staged
            || if root.is_some() {
                from.is_none() || to.is_some() || path.is_some()
            } else {
                from.is_none() || (path.is_none() && !implicit_worktree_content_path)
            })
    {
        bail!(
            "--content requires JSON, a source revision, an optional target revision, and one path"
        );
    }
    let (root, from, to, path) = if let Some(root) = root {
        if staged || to.is_some() || path.is_some() {
            bail!("--root accepts one target revision and an optional path");
        }
        (Some(root), None, None, from)
    } else if implicit_worktree_content_path {
        (None, from, None, to)
    } else if staged {
        if to.is_some() || path.is_some() {
            bail!("--staged accepts at most one optional path");
        }
        (None, None, None, from)
    } else {
        (
            None,
            from,
            to,
            path.map(|p| {
                p.to_str().map(str::to_string).with_context(|| {
                    format!("repository path `{}` is not valid UTF-8", p.display())
                })
            })
            .transpose()?,
        )
    };
    let content_max_bytes = content.then(|| {
        max_content_bytes.map_or(
            graft::repo::DEFAULT_TEXT_DIFF_CONTENT_LIMIT.as_u64(),
            NonZeroU64::get,
        )
    });
    let options = RepositoryDiffOptions {
        mode: Some(if rows {
            RepositoryDiffMode::Rows
        } else {
            RepositoryDiffMode::Default
        }),
        staged,
        root,
        from,
        to,
        path,
        table: None,
        row_limit: None,
        row_after: None,
    };
    Ok(RepositoryCommand::diff_with_kind_and_content(
        options,
        kind.map(path_kind_to_repo),
        content_max_bytes,
    )?
    .with_json(json))
}

fn validate_command_repo_paths(command: &Command) -> Result<()> {
    if let Command::BrowserMove { source, destination } = command {
        validate_cli_repo_path(source, true)?;
        validate_cli_repo_path(destination, true)?;
        return Ok(());
    }
    let (path, lossless_serialization) = match command {
        Command::Diff { no_index: true, .. } => (None, false),
        Command::Add(args) => (args.path.as_deref(), true),
        Command::Rm(args) => (args.path.as_deref(), false),
        Command::Diff { root: Some(_), from: Some(path), .. } => (Some(Path::new(path)), true),
        Command::Diff { staged: true, from: Some(path), .. } => (Some(Path::new(path)), true),
        Command::Diff {
            content: true,
            root: None,
            from: Some(_),
            to: Some(path),
            path: None,
            ..
        } => (Some(Path::new(path)), true),
        Command::Diff { path, .. } | Command::Restore { path, .. } => (path.as_deref(), true),
        Command::Checkout { path, .. } | Command::Resolve { path, .. } => (path.as_deref(), false),
        Command::Export(args) => (args.path.as_deref(), false),
        _ => (None, false),
    };
    if let Some(path) = path {
        validate_cli_repo_path(path, lossless_serialization)?;
    }
    Ok(())
}

fn validate_cli_repo_path(path: &Path, lossless_serialization: bool) -> Result<()> {
    let raw = path
        .to_str()
        .with_context(|| format!("repository path `{}` is not valid UTF-8", path.display()))?;
    if !path.is_absolute() {
        graft::repo::validate_repo_path_identity(raw)?;
    } else {
        #[cfg(not(windows))]
        if raw.contains('\\') {
            bail!(
                "path `{raw}` has an unsupported repository identity: backslashes are not supported in POSIX repository paths"
            );
        }
    }

    if lossless_serialization {
        return Ok(());
    }
    let normalized_whitespace = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized_whitespace != raw || raw.contains('\'') || raw.contains('"') {
        bail!(
            "path `{raw}` has an unsupported repository identity: the CLI cannot serialize this path without changing it"
        );
    }
    Ok(())
}

fn print_output(output: Option<String>) {
    if let Some(output) = output
        && !output.is_empty()
    {
        print!("{output}");
        if !output.ends_with('\n') {
            println!();
        }
    }
}

fn print_log_output(output: Option<String>) -> Result<()> {
    let Some(output) = output.filter(|output| !output.is_empty()) else {
        return Ok(());
    };

    if !std::io::stdout().is_terminal() {
        print_output(Some(output));
        return Ok(());
    }

    let Some((program, arguments)) = configured_pager() else {
        print_output(Some(output));
        return Ok(());
    };
    let mut command = ProcessCommand::new(program);
    command
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let is_less = Path::new(command.get_program())
        .file_name()
        .is_some_and(|name| name == "less");
    if is_less && std::env::var_os("LESS").is_none() {
        command.env("LESS", "FRX");
    }

    let Ok(mut child) = command.spawn() else {
        print_output(Some(output));
        return Ok(());
    };
    let write_result = child
        .stdin
        .take()
        .expect("pager stdin was configured")
        .write_all(output.as_bytes());
    let _ = child.wait();

    match write_result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn configured_pager() -> Option<(String, Vec<String>)> {
    let configured = std::env::var("GIT_PAGER")
        .ok()
        .or_else(|| std::env::var("PAGER").ok())
        .unwrap_or_else(|| "less".to_string());
    let mut words = configured.split_whitespace();
    let program = words.next()?.to_string();
    let arguments = words.map(ToOwned::to_owned).collect();
    Some((program, arguments))
}

fn run_merge_api(db_override: Option<&Path>, command: MergeApiCommand) -> Result<String> {
    let target = resolve_repo_target(db_override, None)?;
    let session = RepositorySession::new(target);
    session.open().map_err(anyhow::Error::from)?;
    let output = run_merge_api_command(&session, command);
    let close = session.close().map_err(anyhow::Error::from);
    close?;
    let value = output?;
    serde_json::to_string(&value).context("failed to serialize merge API output")
}

fn run_merge_api_command(session: &RepositorySession, command: MergeApiCommand) -> Result<Value> {
    macro_rules! j {
        ($expr:expr) => {
            Ok(serde_json::to_value($expr?)?)
        };
    }
    match command {
        MergeApiCommand::Plan { revision, expected_head } => {
            j!(session.plan_merge(&PlanMergeOptions { revision, expected_head }))
        }
        MergeApiCommand::Apply { revision, expected_head, plan_token } => {
            j!(session.apply_merge(&ApplyMergeOptions { revision, expected_head, plan_token }))
        }
        MergeApiCommand::Status => j!(session.get_merge_status()),
        MergeApiCommand::Paths { filter, limit, after, state_token } => j!(session
            .list_merge_paths(&ListMergePathsOptions {
                filter: parse_merge_api_filter(&filter)?,
                limit,
                after,
                expected_state_token: state_token,
            })),
        MergeApiCommand::Conflicts { path, limit, after, state_token } => j!(session
            .list_merge_conflicts(&ListMergeConflictsOptions {
                path,
                limit,
                after,
                expected_state_token: state_token,
            })),
        MergeApiCommand::Version { path, version, max_bytes, state_token } => j!(session
            .read_merge_version(&ReadMergeVersionOptions {
                path,
                version: merge_api_version(version),
                max_bytes,
                expected_state_token: state_token,
            })),
        MergeApiCommand::Path { path, result, state_token } => {
            j!(session.set_merge_path_result(&SetMergePathResultOptions {
                path,
                result: merge_api_result(result),
                expected_state_token: state_token,
            }))
        }
        MergeApiCommand::Row {
            path,
            table,
            identity,
            result,
            state_token,
        } => {
            let identity = serde_json::from_str(&identity)
                .context("merge-api row identity must be valid JSON")?;
            j!(session.resolve_merge_row(&ResolveMergeRowOptions {
                path,
                table,
                identity,
                result: merge_api_result(result),
                expected_state_token: state_token,
            }))
        }
        MergeApiCommand::Text { path, content, state_token } => j!(session
            .write_and_stage_text_result(&WriteAndStageTextResultOptions {
                path,
                content,
                expected_state_token: state_token,
            })),
        MergeApiCommand::Continue { message, state_token } => {
            j!(session.continue_merge(&ContinueMergeOptions {
                message,
                expected_state_token: state_token,
            }))
        }
        MergeApiCommand::Abort { state_token } => {
            j!(session.abort_merge(&AbortMergeOptions { expected_state_token: state_token }))
        }
    }
}

fn parse_merge_api_filter(value: &str) -> Result<MergePathFilter> {
    match value {
        "all" => Ok(MergePathFilter::All),
        "unmerged" => Ok(MergePathFilter::Unmerged),
        "resolved" => Ok(MergePathFilter::Resolved),
        _ => bail!("merge-api paths filter must be all, unmerged, or resolved"),
    }
}

const fn merge_api_version(value: MergeApiVersion) -> MergeVersion {
    match value {
        MergeApiVersion::Base => MergeVersion::Base,
        MergeApiVersion::Ours => MergeVersion::Ours,
        MergeApiVersion::Theirs => MergeVersion::Theirs,
        MergeApiVersion::Result => MergeVersion::Result,
    }
}

const fn merge_api_result(value: MergeApiResult) -> MergePathResult {
    match value {
        MergeApiResult::Ours => MergePathResult::Ours,
        MergeApiResult::Theirs => MergePathResult::Theirs,
    }
}

fn execute_sql(db: &Path, sql: &str) -> Result<Option<String>> {
    let connection = Connection::open(db)
        .with_context(|| format!("failed to open physical SQLite database {}", db.display()))?;
    let mut batch = Batch::new(&connection, sql);
    let mut output = String::new();
    let mut statement_count = 0;
    let mut result_count = 0;

    while let Some(mut stmt) = batch.next()? {
        statement_count += 1;
        if stmt.column_count() == 0 {
            stmt.execute([])?;
            continue;
        }

        if result_count > 0 {
            output.push('\n');
        }
        append_query_output(&mut output, &mut stmt)?;
        result_count += 1;
    }

    if statement_count == 0 {
        bail!("sql command did not contain a SQLite statement");
    }

    Ok(Some(if result_count == 0 {
        "OK".to_string()
    } else {
        output
    }))
}

fn append_query_output(output: &mut String, stmt: &mut rusqlite::Statement<'_>) -> Result<()> {
    let column_count = stmt.column_count();
    let column_names: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    output.push_str(&column_names.join("|"));
    output.push('\n');

    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        for column in 0..column_count {
            if column > 0 {
                output.push('|');
            }
            output.push_str(&render_sql_value(row.get_ref(column)?));
        }
        output.push('\n');
    }
    Ok(())
}

fn render_sql_value(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => value.to_string(),
        ValueRef::Text(value) => String::from_utf8_lossy(value).into_owned(),
        ValueRef::Blob(value) => format!("x'{}'", hex_encode(value)),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn absolute_db_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return Ok(canonical);
    }

    if let (Some(parent), Some(file_name)) = (absolute.parent(), absolute.file_name())
        && let Ok(parent) = std::fs::canonicalize(parent)
    {
        return Ok(parent.join(file_name));
    }

    Ok(absolute)
}

#[cfg(test)]
mod tests {
    use super::*;

    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn parses_repository_independent_delta_commands() {
        let cli = Cli::try_parse_from([
            "graft",
            "delta",
            "create",
            "--base",
            "base.sqlite",
            "--target",
            "target.sqlite",
            "--output",
            "update.graft-delta",
            "--json",
        ])
        .unwrap();
        let Command::Delta { command: DeltaCommand::Create(args) } = cli.command else {
            panic!("expected delta create command");
        };
        assert_eq!(args.base, PathBuf::from("base.sqlite"));
        assert_eq!(args.target, PathBuf::from("target.sqlite"));
        assert_eq!(args.output, PathBuf::from("update.graft-delta"));
        assert!(args.json);

        let cli = Cli::try_parse_from([
            "graft",
            "delta",
            "apply",
            "--base",
            "base.sqlite",
            "--delta",
            "update.graft-delta",
            "--output",
            "restored.sqlite",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Delta { command: DeltaCommand::Apply(_) }
        ));

        let cli =
            Cli::try_parse_from(["graft", "delta", "inspect", "update.graft-delta", "--json"])
                .unwrap();
        assert!(matches!(
            cli.command,
            Command::Delta {
                command: DeltaCommand::Inspect(DeltaInspectArgs { json: true, .. })
            }
        ));
    }

    #[test]
    fn runs_delta_create_inspect_and_apply_without_a_repository() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("base.sqlite");
        let target = directory.path().join("target.sqlite");
        let delta = directory.path().join("update.graft-delta");
        let restored = directory.path().join("restored.sqlite");
        let connection = Connection::open(&base).unwrap();
        connection
            .execute_batch(
                "PRAGMA page_size=4096;
                 CREATE TABLE records(id INTEGER PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO records(value) VALUES ('base');",
            )
            .unwrap();
        drop(connection);
        std::fs::copy(&base, &target).unwrap();
        let connection = Connection::open(&target).unwrap();
        connection
            .execute("UPDATE records SET value = 'target' WHERE id = 1", [])
            .unwrap();
        drop(connection);

        let created = run_delta_command(DeltaCommand::Create(DeltaCreateArgs {
            base: base.clone(),
            target,
            output: delta.clone(),
            json: true,
        }))
        .unwrap();
        let created: Value = serde_json::from_str(&created).unwrap();
        assert_eq!(created["operation"], "sqlite_delta_create");
        assert_eq!(created["delta"]["format"], "graft-sqlite-page-delta-v1");

        let inspected = run_delta_command(DeltaCommand::Inspect(DeltaInspectArgs {
            delta: delta.clone(),
            json: true,
        }))
        .unwrap();
        let inspected: Value = serde_json::from_str(&inspected).unwrap();
        assert_eq!(
            inspected["metadata"]["target_sha256"],
            created["delta"]["target_sha256"]
        );

        run_delta_command(DeltaCommand::Apply(DeltaApplyArgs {
            base,
            delta,
            output: restored.clone(),
            json: true,
        }))
        .unwrap();
        let connection = Connection::open(restored).unwrap();
        let value: String = connection
            .query_row("SELECT value FROM records WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, "target");
    }

    #[test]
    fn parses_log_as_repository_history() {
        let cli = Cli::try_parse_from(["graft", "log"]).unwrap();

        let Command::Log { json, limit, after } = cli.command else {
            panic!("expected log command");
        };
        assert!(!json);
        assert_eq!(limit, None);
        assert_eq!(after, None);
    }

    #[test]
    fn parses_log_json_history() {
        let cli = Cli::try_parse_from(["graft", "log", "--json"]).unwrap();

        let Command::Log { json, limit, after } = cli.command else {
            panic!("expected log command");
        };
        assert!(json);
        assert_eq!(limit, None);
        assert_eq!(after, None);
    }

    #[test]
    fn parses_internal_id_generator() {
        let cli = Cli::try_parse_from(["graft", "id", "log"]).unwrap();

        let Command::Id { kind } = cli.command else {
            panic!("expected id command");
        };
        assert!(matches!(kind, IdKind::Log));
    }

    #[test]
    fn parses_merge_continue_with_message() {
        let cli =
            Cli::try_parse_from(["graft", "merge", "--continue", "-m", "merge feature"]).unwrap();

        let Command::Merge {
            json,
            abort,
            continue_merge,
            message,
            rev,
        } = cli.command
        else {
            panic!("expected merge command");
        };
        assert!(!json);
        assert!(!abort);
        assert!(continue_merge);
        assert_eq!(message.as_deref(), Some("merge feature"));
        assert_eq!(rev, None);
    }

    #[test]
    fn parses_config_get() {
        let cli =
            Cli::try_parse_from(["graft", "config", "get", "files.inline_text_threshold"]).unwrap();

        let Command::Config { command } = cli.command else {
            panic!("expected config command");
        };
        let ConfigCommand::Get { json, key } = command else {
            panic!("expected config get command");
        };
        assert!(!json);
        assert_eq!(key, "files.inline_text_threshold");
    }

    #[test]
    fn parses_config_list_json_flag() {
        let cli = Cli::try_parse_from(["graft", "config", "list", "--json"]).unwrap();

        let Command::Config { command } = cli.command else {
            panic!("expected config command");
        };
        let ConfigCommand::List { json } = command else {
            panic!("expected config list command");
        };
        assert!(json);
    }

    #[test]
    fn parses_config_unset() {
        let cli =
            Cli::try_parse_from(["graft", "config", "unset", "merge.semantic_keys.documents"])
                .unwrap();

        let Command::Config { command } = cli.command else {
            panic!("expected config command");
        };
        let ConfigCommand::Unset { json, key } = command else {
            panic!("expected config unset command");
        };
        assert!(!json);
        assert_eq!(key, "merge.semantic_keys.documents");
    }

    #[test]
    fn parses_no_index_sqlite_file_diff() {
        let cli = Cli::try_parse_from([
            "graft",
            "diff",
            "--no-index",
            "--rows",
            "--json",
            "old.sqlite",
            "new.sqlite",
        ])
        .unwrap();
        let Command::Diff {
            no_index,
            rows,
            staged,
            kind,
            content,
            root,
            from,
            to,
            path,
            json,
            ..
        } = cli.command
        else {
            panic!("expected diff command");
        };
        assert!(no_index);
        assert!(rows);
        assert!(!staged);
        assert_eq!(kind, None);
        assert!(!content);
        assert_eq!(root, None);
        assert_eq!(from.as_deref(), Some("old.sqlite"));
        assert_eq!(to.as_deref(), Some("new.sqlite"));
        assert_eq!(path, None);
        assert!(json);

        assert!(
            Cli::try_parse_from([
                "graft",
                "diff",
                "--no-index",
                "--staged",
                "old.sqlite",
                "new.sqlite",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "graft",
                "diff",
                "--no-index",
                "old.sqlite",
                "new.sqlite",
                "third.sqlite",
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_sql_command() {
        let cli = Cli::try_parse_from(["graft", "sql", "select", "1"]).unwrap();

        let Command::Sql { sql } = cli.command else {
            panic!("expected sql command");
        };
        assert_eq!(sql, ["select", "1"]);
    }

    #[test]
    fn init_command_initializes_current_directory() {
        let _guard = CWD_LOCK.lock().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        std::env::set_current_dir(temp_dir.path()).unwrap();

        let result = run_command(Command::Init(InitArgs { json: false }), None);
        std::env::set_current_dir(original_dir).unwrap();
        result.unwrap();

        let repo = graft::repo::Repository::open(temp_dir.path()).unwrap();
        assert!(repo.graft_dir().join("config.toml").exists());
        assert!(!temp_dir.path().join("app.db").exists());
    }

    #[test]
    fn sql_command_writes_a_physical_worktree_database() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = temp_dir.path().join("app.db");
        graft::repo::Repository::init(temp_dir.path()).unwrap();

        let output = run_sql(
            Some(&db),
            &[String::from(
                "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO users(name) VALUES ('Alice'), ('Bob'); \
                 SELECT name FROM users ORDER BY id;",
            )],
        )
        .unwrap()
        .unwrap();
        assert!(output.contains("name\nAlice\nBob\n"), "{output}");
        assert!(db.is_file());

        let status = run_repo_cmd(
            Some(&db),
            None,
            RepositoryCommand::status(None).with_json(false),
        )
        .unwrap()
        .unwrap();
        assert!(status.contains("untracked: app.db"), "{status}");
    }

    #[cfg(not(windows))]
    #[test]
    fn repo_commands_preserve_question_marks_in_paths() {
        let _guard = CWD_LOCK.lock().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let worktree = temp_dir.path().join("space ? #");
        let repo = graft::repo::Repository::init(&worktree).unwrap();
        std::env::set_current_dir(&worktree).unwrap();

        let output = run_repo_cmd(None, None, RepositoryCommand::status_json())
            .unwrap()
            .expect("status pragma should return JSON");
        std::env::set_current_dir(original_dir).unwrap();

        assert!(
            output.contains(&repo.worktree().display().to_string()),
            "{output}"
        );
        assert!(!temp_dir.path().join("space ").exists());
    }

    #[cfg(windows)]
    #[test]
    fn repo_commands_accept_windows_verbatim_database_paths() {
        let _guard = CWD_LOCK.lock().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let repo = graft::repo::Repository::init(temp_dir.path()).unwrap();
        std::env::set_current_dir(repo.worktree()).unwrap();

        let output = run_repo_cmd(None, None, RepositoryCommand::status_json())
            .unwrap()
            .expect("status pragma should return JSON");
        std::env::set_current_dir(original_dir).unwrap();

        assert!(output.contains("\"current_branch\":\"main\""), "{output}");
    }

    #[test]
    fn repository_status_reports_untracked_artifacts_after_physical_sql_writes() {
        let temp_dir = tempfile::tempdir().unwrap();
        let eidos_dir = temp_dir.path().join(".eidos");
        let files_dir = eidos_dir.join("files");
        std::fs::create_dir_all(&files_dir).unwrap();
        let db = eidos_dir.join("db.sqlite3");
        graft::repo::Repository::init(&eidos_dir).unwrap();
        std::fs::write(files_dir.join("icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();

        run_sql(
            Some(&db),
            &[String::from(
                "CREATE TABLE app_state(id INTEGER PRIMARY KEY);",
            )],
        )
        .unwrap();
        let output = run_repo_cmd(Some(&db), None, RepositoryCommand::status_json())
            .unwrap()
            .unwrap();

        assert!(output.contains(r#""path":"files/icon.png""#), "{output}");
        assert!(output.contains(r#""kind":"binary_file""#), "{output}");
        assert!(output.contains(r#""storage":"external""#), "{output}");
    }

    #[test]
    fn sql_command_requires_explicit_db_and_existing_graft_repo() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = temp_dir.path().join("app.db");

        let err = run_sql(
            Some(&db),
            &[String::from("CREATE TABLE users(id INTEGER PRIMARY KEY)")],
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("not a Graft repository"),
            "{err:#}"
        );

        let err = run_sql(None, &[String::from("SELECT 1")]).unwrap_err();
        assert!(err.to_string().contains("requires --db <path>"), "{err:#}");
    }

    #[test]
    fn remote_uri_help_describes_canonical_and_compatibility_forms() {
        for args in [
            &["graft", "clone", "--help"][..],
            &["graft", "remote", "add", "--help"][..],
            &["graft", "remote", "set-url", "--help"][..],
        ] {
            let help = Cli::try_parse_from(args.iter().copied())
                .err()
                .expect("help should stop argument parsing")
                .to_string();
            assert!(help.contains("https://host/org/repo"), "{help}");
            assert!(help.contains("graft+https://host/org/repo"), "{help}");
            assert!(
                help.contains("graft+http://host/org/repo for local use"),
                "{help}"
            );
        }
    }

    #[test]
    fn clone_defaults_to_an_anonymous_workspace_session() {
        let _guard = CWD_LOCK.lock().unwrap();
        let original_dir = std::env::current_dir().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        std::env::set_current_dir(temp_dir.path()).unwrap();

        let result = resolve_clone_workspace_session(None);

        std::env::set_current_dir(original_dir).unwrap();
        assert_eq!(
            result.unwrap(),
            std::fs::canonicalize(temp_dir.path())
                .unwrap()
                .join(graft::repo::GRAFT_DIR)
        );
    }

    #[test]
    fn resolve_requires_a_side() {
        assert!(Cli::try_parse_from(["graft", "resolve"]).is_err());
    }

    #[test]
    fn parses_branch_force_delete() {
        let cli = Cli::try_parse_from(["graft", "branch", "-D", "feature/search"]).unwrap();

        let Command::Branch {
            json,
            delete,
            force_delete,
            move_branch,
            force_move,
            set_upstream_to,
            unset_upstream,
            remote,
            all,
            name,
            start_point,
        } = cli.command
        else {
            panic!("expected branch command");
        };
        assert!(!json);
        assert!(!delete);
        assert!(force_delete);
        assert!(!move_branch);
        assert!(!force_move);
        assert_eq!(set_upstream_to, None);
        assert!(!unset_upstream);
        assert!(!remote);
        assert!(!all);
        assert_eq!(name.as_deref(), Some("feature/search"));
        assert_eq!(start_point, None);
    }

    #[test]
    fn parses_branch_rename_flags() {
        let cli = Cli::try_parse_from(["graft", "branch", "-m", "feature/query"]).unwrap();
        let Command::Branch {
            move_branch,
            force_move,
            name,
            start_point,
            ..
        } = cli.command
        else {
            panic!("expected branch command");
        };
        assert!(move_branch);
        assert!(!force_move);
        assert_eq!(name.as_deref(), Some("feature/query"));
        assert_eq!(start_point, None);

        let cli = Cli::try_parse_from(["graft", "branch", "-M", "feature/search", "feature/query"])
            .unwrap();
        let Command::Branch {
            move_branch,
            force_move,
            name,
            start_point,
            ..
        } = cli.command
        else {
            panic!("expected branch command");
        };
        assert!(!move_branch);
        assert!(force_move);
        assert_eq!(name.as_deref(), Some("feature/search"));
        assert_eq!(start_point.as_deref(), Some("feature/query"));
    }

    #[test]
    fn rejects_posix_backslash_repo_path_before_pragma_serialization() {
        let cli =
            Cli::try_parse_from(["graft", "restore", "--source", "HEAD", "foo\\bar.md"]).unwrap();
        let err = validate_command_repo_paths(&cli.command).unwrap_err();
        assert!(
            err.to_string()
                .contains("backslashes are not supported in POSIX repository paths"),
            "{err}"
        );
    }

    #[test]
    fn parses_branch_upstream_flags() {
        let cli = Cli::try_parse_from([
            "graft",
            "branch",
            "--set-upstream-to",
            "origin/main",
            "feature/search",
        ])
        .unwrap();

        let Command::Branch {
            json,
            delete,
            force_delete,
            move_branch,
            force_move,
            set_upstream_to,
            unset_upstream,
            remote,
            all,
            name,
            start_point,
        } = cli.command
        else {
            panic!("expected branch command");
        };
        assert!(!json);
        assert!(!delete);
        assert!(!force_delete);
        assert!(!move_branch);
        assert!(!force_move);
        assert_eq!(set_upstream_to.as_deref(), Some("origin/main"));
        assert!(!unset_upstream);
        assert!(!remote);
        assert!(!all);
        assert_eq!(name.as_deref(), Some("feature/search"));
        assert_eq!(start_point, None);

        let cli =
            Cli::try_parse_from(["graft", "branch", "--unset-upstream", "feature/search"]).unwrap();

        let Command::Branch { unset_upstream, name, .. } = cli.command else {
            panic!("expected branch command");
        };
        assert!(unset_upstream);
        assert_eq!(name.as_deref(), Some("feature/search"));

        let cli = Cli::try_parse_from(["graft", "branch", "-u", "origin/main", "feature/search"])
            .unwrap();

        let Command::Branch { set_upstream_to, name, .. } = cli.command else {
            panic!("expected branch command");
        };
        assert_eq!(set_upstream_to.as_deref(), Some("origin/main"));
        assert_eq!(name.as_deref(), Some("feature/search"));
    }

    #[test]
    fn parses_branch_remote_and_all_flags() {
        let cli = Cli::try_parse_from(["graft", "branch", "-r"]).unwrap();
        let Command::Branch { remote, all, name, start_point, .. } = cli.command else {
            panic!("expected branch command");
        };
        assert!(remote);
        assert!(!all);
        assert_eq!(name, None);
        assert_eq!(start_point, None);

        let cli = Cli::try_parse_from(["graft", "branch", "--all"]).unwrap();
        let Command::Branch { remote, all, name, start_point, .. } = cli.command else {
            panic!("expected branch command");
        };
        assert!(!remote);
        assert!(all);
        assert_eq!(name, None);
        assert_eq!(start_point, None);
    }

    #[test]
    fn parses_remote_remove_alias() {
        let cli = Cli::try_parse_from(["graft", "remote", "rm", "origin"]).unwrap();

        let Command::Remote {
            command: RemoteCommand::Remove { json, name },
        } = cli.command
        else {
            panic!("expected remote remove command");
        };
        assert!(!json);
        assert_eq!(name, "origin");
    }

    #[test]
    fn parses_remote_rename_aliases() {
        let cli = Cli::try_parse_from(["graft", "remote", "rename", "origin", "upstream"]).unwrap();
        let Command::Remote {
            command: RemoteCommand::Rename { json, old, new },
        } = cli.command
        else {
            panic!("expected remote rename command");
        };
        assert!(!json);
        assert_eq!(old, "origin");
        assert_eq!(new, "upstream");

        let cli = Cli::try_parse_from(["graft", "remote", "mv", "backup", "archive"]).unwrap();
        let Command::Remote {
            command: RemoteCommand::Rename { json, old, new },
        } = cli.command
        else {
            panic!("expected remote rename command");
        };
        assert!(!json);
        assert_eq!(old, "backup");
        assert_eq!(new, "archive");
    }

    #[test]
    fn parses_remote_url_commands() {
        let cli = Cli::try_parse_from(["graft", "remote", "get-url", "origin"]).unwrap();
        let Command::Remote {
            command: RemoteCommand::GetUrl { json, name },
        } = cli.command
        else {
            panic!("expected remote get-url command");
        };
        assert!(!json);
        assert_eq!(name, "origin");

        let cli = Cli::try_parse_from([
            "graft",
            "remote",
            "set-url",
            "origin",
            "fs:///srv/graft/app",
        ])
        .unwrap();
        let Command::Remote {
            command: RemoteCommand::SetUrl { json, name, uri },
        } = cli.command
        else {
            panic!("expected remote set-url command");
        };
        assert!(!json);
        assert_eq!(name, "origin");
        assert_eq!(uri, "fs:///srv/graft/app");
    }

    #[test]
    fn parses_remote_prune_command() {
        let cli = Cli::try_parse_from(["graft", "remote", "prune", "origin"]).unwrap();
        let Command::Remote {
            command: RemoteCommand::Prune { json, name },
        } = cli.command
        else {
            panic!("expected remote prune command");
        };
        assert!(!json);
        assert_eq!(name, "origin");
    }

    #[test]
    fn parses_ls_remote_command() {
        let cli = Cli::try_parse_from(["graft", "ls-remote", "origin"]).unwrap();
        let Command::LsRemote { json, remote } = cli.command else {
            panic!("expected ls-remote command");
        };
        assert!(!json);
        assert_eq!(remote, "origin");
    }

    #[test]
    fn parses_tag_create_and_delete() {
        let cli = Cli::try_parse_from(["graft", "tag", "v1.0", "HEAD~1"]).unwrap();

        let Command::Tag {
            json,
            list,
            delete,
            annotated,
            message,
            name,
            rev,
        } = cli.command
        else {
            panic!("expected tag command");
        };
        assert!(!json);
        assert!(!list);
        assert!(!delete);
        assert!(!annotated);
        assert_eq!(message, None);
        assert_eq!(name.as_deref(), Some("v1.0"));
        assert_eq!(rev.as_deref(), Some("HEAD~1"));

        let cli = Cli::try_parse_from(["graft", "tag", "-d", "v1.0"]).unwrap();
        let Command::Tag {
            json,
            list,
            delete,
            annotated,
            message,
            name,
            rev,
        } = cli.command
        else {
            panic!("expected tag command");
        };
        assert!(!json);
        assert!(!list);
        assert!(delete);
        assert!(!annotated);
        assert_eq!(message, None);
        assert_eq!(name.as_deref(), Some("v1.0"));
        assert_eq!(rev, None);

        let cli = Cli::try_parse_from(["graft", "tag", "-a", "-m", "release 1.0", "v1.0", "HEAD"])
            .unwrap();
        let Command::Tag {
            json,
            list,
            delete,
            annotated,
            message,
            name,
            rev,
        } = cli.command
        else {
            panic!("expected tag command");
        };
        assert!(!json);
        assert!(!list);
        assert!(!delete);
        assert!(annotated);
        assert_eq!(message.as_deref(), Some("release 1.0"));
        assert_eq!(name.as_deref(), Some("v1.0"));
        assert_eq!(rev.as_deref(), Some("HEAD"));

        let cli = Cli::try_parse_from(["graft", "tag", "-l"]).unwrap();
        let Command::Tag { json, list, name, rev, .. } = cli.command else {
            panic!("expected tag command");
        };
        assert!(!json);
        assert!(list);
        assert_eq!(name, None);
        assert_eq!(rev, None);
    }
}
