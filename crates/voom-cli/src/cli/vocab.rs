//! Clap value enums that mirror shared store/core vocabulary.
//!
//! The store and core crates carry no `clap` dependency, so each vocabulary
//! type gets a CLI-side mirror. Every mirror is declared once through
//! `vocabulary_arg!`, which derives the enum and its conversion to the domain
//! type. Mirrors shown in help defaults also get `Display` via `display_via_domain!`.
use clap::ValueEnum;

macro_rules! vocabulary_arg {
    (
        $arg:ident => $target:path, $convert:ident, $rename:tt {
            $($variant:ident),+ $(,)?
        }
    ) => {
        #[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
        #[value(rename_all = $rename)]
        pub enum $arg {
            $($variant),+
        }

        impl $arg {
            #[must_use]
            pub const fn $convert(self) -> $target {
                match self {
                    $(Self::$variant => <$target>::$variant),+
                }
            }
        }
    };
}

/// `Display` that delegates to the domain type's `as_str()`, so wire strings
/// shown in help defaults and messages cannot drift from the domain vocabulary.
macro_rules! display_via_domain {
    ($($arg:ident => $convert:ident),+ $(,)?) => {
        $(
            impl std::fmt::Display for $arg {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str(self.$convert().as_str())
                }
            }
        )+
    };
}

vocabulary_arg!(ScanSessionStatusArg => voom_core::ScanSessionStatus, to_core, "snake_case" {
    Requested, Running, Succeeded, Failed, Cancelled, Stale,
});
vocabulary_arg!(IssueStatusArg => voom_store::repo::issues::IssueStatus, to_store, "snake_case" {
    Open, Planned, Resolved, Suppressed, Accepted,
});
vocabulary_arg!(IssuePriorityArg => voom_core::IssuePriority, to_core, "snake_case" {
    Urgent, High, Normal, Low, Someday,
});
vocabulary_arg!(IssueSeverityArg => voom_core::IssueSeverity, to_core, "snake_case" {
    Critical, High, Medium, Low, Info,
});
vocabulary_arg!(
    SchedulePriorityArg => voom_store::repo::policy::scheduling_policies::SchedulePriority,
    to_store, "snake_case" {
        NewestFirst, OldestFirst, SmallestFirst, LargestFirst,
    }
);
vocabulary_arg!(
    CommitModeArg => voom_store::repo::policy::safety_policies::CommitMode, to_store, "snake_case" {
        AddOnly, Replace, Delete, Archive,
    }
);
vocabulary_arg!(
    VerificationLevelArg => voom_store::repo::policy::safety_policies::VerificationLevel,
    to_store, "snake_case" {
        None, QuickDecode, Full,
    }
);
vocabulary_arg!(BackupStatusArg => voom_store::repo::media::backups::BackupStatus, to_store, "lowercase" {
    Pending, Verified, Failed,
});
vocabulary_arg!(
    LocalWorkerKindArg => voom_control_plane::workers::LocalWorkerKind, to_control_plane, "lowercase" {
        Ffmpeg, Mkvtoolnix,
    }
);
vocabulary_arg!(
    LeaseStateArg => voom_store::repo::execution::leases::LeaseState, to_store, "snake_case" {
        Held, Released, Expired, ForceReleased,
    }
);
vocabulary_arg!(JobStateArg => voom_store::repo::execution::jobs::JobState, to_store, "snake_case" {
    Open, Succeeded, Failed, Cancelled,
});
vocabulary_arg!(
    TicketStateArg => voom_store::repo::execution::tickets::TicketState, to_store, "snake_case" {
        Pending, Ready, Leased, Succeeded, Failed,
    }
);
vocabulary_arg!(NodeKindArg => voom_store::repo::execution::nodes::NodeKind, to_store, "lowercase" {
    Local, Remote, Synthetic,
});
vocabulary_arg!(NodeStatusArg => voom_store::repo::execution::nodes::NodeStatus, to_store, "lowercase" {
    Registered, Active, Stale, Retired,
});
vocabulary_arg!(WorkerKindArg => voom_store::repo::execution::workers::WorkerKind, to_store, "lowercase" {
    Local, Remote, Synthetic,
});
vocabulary_arg!(
    WorkerStatusArg => voom_store::repo::execution::workers::WorkerStatus, to_store, "lowercase" {
        Registered, Active, Stale, Retired,
    }
);
vocabulary_arg!(LogFormatArg => voom_core::LogFormat, to_core, "lowercase" {
    Text, Json,
});
vocabulary_arg!(
    ExternalSystemKindArg => voom_store::repo::external::systems::ExternalSystemKind,
    to_store, "snake_case" {
        Plex, Jellyfin, Emby, Radarr, Sonarr, Bazarr, S3, Filesystem, Custom,
    }
);
vocabulary_arg!(
    PathVisibilityArg => voom_store::repo::external::path_mappings::PathVisibility,
    to_store, "snake_case" {
        ReadOnly, ReadWrite,
    }
);
vocabulary_arg!(
    LibraryMediaKindArg => voom_store::repo::library::libraries::LibraryMediaKind,
    to_store, "snake_case" {
        Movie, Episode, Personal, Unknown,
    }
);
vocabulary_arg!(StorageProviderKindArg => voom_core::StorageProviderKind, to_store, "snake_case" {
    LocalFilesystem,
});
vocabulary_arg!(
    LibraryScanModeArg => voom_store::repo::library::library_roots::LibraryScanMode,
    to_store, "snake_case" {
        ExplicitOnly, ManualRecursive, WatchEnabled,
    }
);
vocabulary_arg!(
    SymlinkPolicyArg => voom_store::repo::library::library_roots::SymlinkPolicy, to_store, "snake_case" {
        Reject, Follow,
    }
);
vocabulary_arg!(
    HiddenFilePolicyArg => voom_store::repo::library::library_roots::HiddenFilePolicy,
    to_store, "snake_case" {
        Ignore, Include,
    }
);

display_via_domain!(
    VerificationLevelArg => to_store,
    PathVisibilityArg => to_store,
    LibraryMediaKindArg => to_store,
    StorageProviderKindArg => to_store,
    LibraryScanModeArg => to_store,
    SymlinkPolicyArg => to_store,
    HiddenFilePolicyArg => to_store,
);

impl LogFormatArg {
    /// Canonical lowercase name accepted by `voom_core::LogFormat::parse`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}
