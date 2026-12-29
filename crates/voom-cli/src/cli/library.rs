use clap::{Args, Subcommand};
use std::path::PathBuf;
use voom_core::quality_score::{QualityLimit, QualityVerdict};

use super::vocab::{
    BackupStatusArg, HiddenFilePolicyArg, LibraryMediaKindArg, LibraryScanModeArg,
    StorageProviderKindArg, SymlinkPolicyArg,
};

#[derive(Subcommand, Debug, Clone)]
pub enum LibraryCommand {
    /// Create a library.
    Add {
        #[arg(long)]
        slug: String,
        #[arg(long)]
        display_name: String,
        #[arg(long, default_value_t = LibraryMediaKindArg::Unknown)]
        media_kind: LibraryMediaKindArg,
        #[arg(long)]
        description: Option<String>,
        /// Create the library disabled.
        #[arg(long)]
        disabled: bool,
    },
    /// List libraries.
    List,
    /// Show one library.
    Show {
        #[arg(long)]
        library_id: u64,
    },
    /// Update a library's mutable attributes.
    Update {
        #[arg(long)]
        library_id: u64,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        media_kind: Option<LibraryMediaKindArg>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Enable a library.
    Enable {
        #[arg(long)]
        library_id: u64,
    },
    /// Disable a library (its roots refuse scans until re-enabled).
    Disable {
        #[arg(long)]
        library_id: u64,
    },
    /// Delete a library only when it has no durable roots.
    Remove {
        #[arg(long)]
        library_id: u64,
    },
    /// Set or clear a library's default quality scoring profile.
    SetDefaultScoringProfile {
        #[arg(long)]
        library_id: u64,
        /// Scoring profile name to set as the default. Omit with `--clear` to
        /// remove the default.
        #[arg(long, required_unless_present = "clear", conflicts_with = "clear")]
        scoring_profile: Option<String>,
        /// Clear the library's default scoring profile.
        #[arg(long)]
        clear: bool,
    },
    /// Manage library roots.
    #[command(subcommand)]
    Root(LibraryRootCommand),
}

#[derive(Subcommand, Debug, Clone)]
pub enum LibraryRootCommand {
    /// Add a configured node-owned storage root.
    Add(LibraryRootAddArgs),
    /// List roots, optionally filtered to one library.
    List {
        #[arg(long)]
        library_id: Option<u64>,
    },
    /// Show one root.
    Show {
        #[arg(long)]
        root_id: u64,
    },
    /// Update a root's mutable discovery settings.
    Update(LibraryRootUpdateArgs),
    /// Enable a root.
    Enable {
        #[arg(long)]
        root_id: u64,
    },
    /// Disable a root (refuses scans until re-enabled).
    Disable {
        #[arg(long)]
        root_id: u64,
    },
    /// Assign an unassigned migrated root to its logical owner.
    AssignOwner {
        #[arg(long)]
        root_id: u64,
        #[arg(long)]
        owner_node_id: u64,
    },
    /// Terminally retire a root while retaining its durable identity.
    Retire {
        #[arg(long)]
        root_id: u64,
    },
}

#[derive(Args, Debug, Clone)]
pub struct LibraryRootAddArgs {
    #[arg(long)]
    pub library_id: u64,
    #[arg(long)]
    pub owner_node_id: u64,
    #[arg(long)]
    pub provider: StorageProviderKindArg,
    #[arg(long)]
    pub provider_locator: String,
    #[arg(long)]
    pub display_locator: Option<String>,
    #[arg(long, default_value_t = LibraryScanModeArg::ManualRecursive)]
    pub scan_mode: LibraryScanModeArg,
    /// Scan only main files that match, or that are in a folder that matches. `*` stands for any part
    /// of a name, `?` for one character, `**` for any number of folders. A pattern without `/`
    /// matches a name at any depth, another one the path from the root. Can be repeated. Match the
    /// names of converted files too. If one is left out, its original is converted again; if it
    /// replaced its original, the film leaves the library.
    #[arg(long = "include-glob")]
    pub include_glob: Vec<String>,
    /// Leave out files and folders that match, with the same pattern signs as `--include-glob`. The
    /// next full scan marks files that VOOM knew before as absent. Can be repeated. Do not leave out
    /// converted files, for the reasons given at `--include-glob`.
    #[arg(long = "exclude-glob")]
    pub exclude_glob: Vec<String>,
    /// Primary-media extension allowlist. Empty = the built-in default set. Include the extension of
    /// converted files, for the reasons given at `--include-glob`.
    #[arg(long = "extension")]
    pub extension: Vec<String>,
    #[arg(long, default_value_t = SymlinkPolicyArg::Reject)]
    pub symlink_policy: SymlinkPolicyArg,
    #[arg(long, default_value_t = HiddenFilePolicyArg::Ignore)]
    pub hidden_file_policy: HiddenFilePolicyArg,
    #[arg(long)]
    pub max_depth: Option<u32>,
    #[arg(long, default_value_t = 0)]
    pub stability_seconds: u32,
    #[arg(long, default_value_t = 0)]
    pub debounce_seconds: u32,
    #[arg(long)]
    pub output_root: Option<u64>,
    #[arg(long)]
    pub staging_root: Option<u64>,
    #[arg(long)]
    pub backup_root: Option<u64>,
    /// Create the root disabled.
    #[arg(long)]
    pub disabled: bool,
}

#[derive(Args, Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an independent command line flag"
)]
pub struct LibraryRootUpdateArgs {
    #[arg(long)]
    pub root_id: u64,
    /// Scan only main files that match, or that are in a folder that matches. `*` stands for any part
    /// of a name, `?` for one character, `**` for any number of folders. A pattern without `/`
    /// matches a name at any depth, another one the path from the root. Can be repeated. Match the
    /// names of converted files too. If one is left out, its original is converted again; if it
    /// replaced its original, the film leaves the library.
    #[arg(long = "include-glob")]
    pub include_glob: Option<Vec<String>>,
    /// Remove all include patterns.
    #[arg(long, conflicts_with = "include_glob")]
    pub clear_include_globs: bool,
    /// Leave out files and folders that match, with the same pattern signs as `--include-glob`. The
    /// next full scan marks files that VOOM knew before as absent. Can be repeated. Do not leave out
    /// converted files, for the reasons given at `--include-glob`.
    #[arg(long = "exclude-glob")]
    pub exclude_glob: Option<Vec<String>>,
    /// Remove all exclude patterns.
    #[arg(long, conflicts_with = "exclude_glob")]
    pub clear_exclude_globs: bool,
    /// Replace the primary-media extension allowlist. Include the extension of converted files, for
    /// the reasons given at `--include-glob`.
    #[arg(long = "extension")]
    pub extension: Option<Vec<String>>,
    #[arg(long)]
    pub scan_mode: Option<LibraryScanModeArg>,
    #[arg(long)]
    pub symlink_policy: Option<SymlinkPolicyArg>,
    #[arg(long)]
    pub hidden_file_policy: Option<HiddenFilePolicyArg>,
    #[arg(long)]
    pub max_depth: Option<u32>,
    #[arg(long)]
    pub stability_seconds: Option<u32>,
    #[arg(long)]
    pub debounce_seconds: Option<u32>,
    #[arg(long)]
    pub output_root: Option<u64>,
    /// Clear the default output root.
    #[arg(long, conflicts_with = "output_root")]
    pub clear_output_root: bool,
    #[arg(long)]
    pub staging_root: Option<u64>,
    /// Clear the default staging root.
    #[arg(long, conflicts_with = "staging_root")]
    pub clear_staging_root: bool,
    #[arg(long)]
    pub backup_root: Option<u64>,
    /// Clear the default backup root.
    #[arg(long, conflicts_with = "backup_root")]
    pub clear_backup_root: bool,
    /// Allow this root's originals to be replaced by their converted files, and hold each
    /// replaced original for this many days.
    #[arg(
        long,
        value_name = "DAYS",
        num_args = 0..=1,
        default_missing_value = "30",
        value_parser = clap::value_parser!(u32).range(1..=36500)
    )]
    pub hold_originals_days: Option<u32>,
    /// Do not replace originals of this root any more. Originals held now stay held.
    #[arg(long, conflicts_with = "hold_originals_days")]
    pub clear_hold_originals_days: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum FileCommand {
    /// Show the changes made to a file, the policy decisions behind them, and every command that
    /// was run, back to the original file.
    #[command(group(clap::ArgGroup::new("subject").required(true).args(["path", "record"])))]
    Explain {
        /// A library file or delivered output, by the path its owner node uses. The file may have
        /// been replaced since.
        path: Option<String>,
        /// The `VOOM_RECORD` number in a converted file.
        #[arg(long)]
        record: Option<u64>,
        /// The storage root to look in, when several nodes have a file at the path.
        #[arg(long, conflicts_with = "record")]
        root: Option<u64>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum OriginalCommand {
    /// Compare a converted file with its original: read the original to its end, decode the
    /// converted file, and list what is missing or damaged. Changes no file.
    Check {
        /// The original or the converted file, by the path its owner node uses.
        path: String,
        /// The storage root to look in, when several nodes have a file at the path.
        #[arg(long)]
        root: Option<u64>,
        /// Exit after requesting; `voom file explain` shows the result later.
        #[arg(long)]
        no_wait: bool,
    },
    /// Check a converted file, move its original to the holding folder of the library, and give
    /// the converted file the original's place, title and date. The library root must allow it:
    /// see `voom library root update --hold-originals-days`. Repeat the command to go on with a
    /// replacement that got stuck.
    Replace(OriginalSelection),
    /// Put a held original back, and hold the converted file instead. Later runs leave the
    /// original alone unless they get `--retest`.
    Undo(OriginalSelection),
    /// Delete the held files whose holding time is over. The file that stays is read to its end
    /// before each one. Runs delete them too.
    Purge,
    /// List every replacement with its state, where the original is held and until when, and what
    /// held files take of each library root.
    List,
}

#[derive(clap::Args, Debug, Clone)]
#[command(group(clap::ArgGroup::new("selection").required(true).args(["path", "job"])))]
pub struct OriginalSelection {
    /// The original or the converted file, by the path its owner node uses.
    pub path: Option<String>,
    /// The storage root to look in, when several nodes have a file at the path.
    #[arg(long, conflicts_with = "job")]
    pub root: Option<u64>,
    /// Every file this job worked on, one after the other.
    #[arg(long)]
    pub job: Option<u64>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum QualityCommand {
    /// Compare converted files with their originals picture by picture and store the scores.
    /// Changes no file.
    Score(QualityScoreArgs),
    /// List the newest scores of each file.
    List {
        /// Only the files this job worked on.
        #[arg(long)]
        job: Option<u64>,
        /// Only files that miss this limit or have no value for it, the worst first, such as
        /// "banding.added <= 2". Can be given more than once.
        #[arg(long, value_name = "LIMIT")]
        require: Vec<QualityLimit>,
        /// Only files with this result of the limits of their policy, the worst first: `low`,
        /// `not_scored` or `passed`.
        #[arg(long)]
        verdict: Option<QualityVerdict>,
    },
    /// Show the newest scores of one file and its weakest scenes.
    Show(QualityFileArgs),
    /// Keep a converted file that missed a limit: it can replace its original now. Counts until the
    /// file is scored again.
    Accept(QualityFileArgs),
    /// Keep the original of a converted file instead. Later runs leave the original alone, unless
    /// they get `--retest`. The converted file is no longer known, and stays where it is.
    Reject(QualityFileArgs),
    /// Write one HTML page with the scores and sizes of all files a job converted, and pictures of
    /// their weakest scenes. Changes no video file.
    Report {
        /// Every converted file this job worked on.
        #[arg(long)]
        job: u64,
        /// The page to write. A file that is already there is not replaced.
        #[arg(long, value_name = "FILE")]
        output: PathBuf,
    },
}

#[derive(clap::Args, Debug, Clone)]
pub struct QualityFileArgs {
    /// The original or the converted file, by the path its owner node uses.
    pub path: String,
    /// The storage root to look in, when several nodes have a file at the path.
    #[arg(long)]
    pub root: Option<u64>,
}

#[derive(clap::Args, Debug, Clone)]
#[command(group(clap::ArgGroup::new("selection").required(true).args(["path", "job"])))]
pub struct QualityScoreArgs {
    /// The original or the converted file, by the path its owner node uses.
    pub path: Option<String>,
    /// The storage root to look in, when several nodes have a file at the path.
    #[arg(long, conflicts_with = "job")]
    pub root: Option<u64>,
    /// Every converted file this job worked on.
    #[arg(long)]
    pub job: Option<u64>,
    /// Use this scorer, such as `vmaf`. Can be given more than once. Without it, all scorers of the
    /// node's running workers are used.
    #[arg(long, value_name = "NAME")]
    pub scorer: Vec<String>,
    /// Exit after requesting; `voom quality show` has the scores later.
    #[arg(long)]
    pub no_wait: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum BackupCommand {
    /// List backup records, optionally filtered by status.
    List {
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(long)]
        status: Option<BackupStatusArg>,
        /// Keyset cursor: return backups after this id (`next_cursor` from a
        /// prior page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
    },
    /// Show one backup record.
    Show {
        #[arg(long)]
        backup_id: u64,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum BundleCommand {
    /// List asset bundles with their member counts.
    List {
        #[arg(long, default_value_t = 100)]
        limit: u32,
        /// Keyset cursor: return bundles after this id (`next_cursor` from a
        /// prior page). See ADR 0031.
        #[arg(long)]
        after_id: Option<u64>,
    },
    /// Show one bundle: members, roles, and media work/variant lineage.
    Show {
        #[arg(long)]
        bundle_id: u64,
    },
}
