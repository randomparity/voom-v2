use voom_core::{FileLocationId, ProviderRelativeLocator, StorageRootId, VoomError};

/// `media_works.kind` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaWorkKind {
    Movie,
    Episode,
    Personal,
    Unknown,
}

impl MediaWorkKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Episode => "episode",
            Self::Personal => "personal",
            Self::Unknown => "unknown",
        }
    }

    pub(super) fn parse(s: &str) -> Result<Self, VoomError> {
        match s {
            "movie" => Ok(Self::Movie),
            "episode" => Ok(Self::Episode),
            "personal" => Ok(Self::Personal),
            "unknown" => Ok(Self::Unknown),
            other => Err(VoomError::database(format!(
                "media_works.kind {other:?} not in vocab"
            ))),
        }
    }
}

/// `file_versions.produced_by` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProducedBy {
    Ingest,
    Transcode,
    Remux,
    Restore,
    ExternalObserved,
    StagedCommit,
}

impl ProducedBy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ingest => "ingest",
            Self::Transcode => "transcode",
            Self::Remux => "remux",
            Self::Restore => "restore",
            Self::ExternalObserved => "external_observed",
            Self::StagedCommit => "staged_commit",
        }
    }

    pub(super) fn parse(s: &str) -> Result<Self, VoomError> {
        match s {
            "ingest" => Ok(Self::Ingest),
            "transcode" => Ok(Self::Transcode),
            "remux" => Ok(Self::Remux),
            "restore" => Ok(Self::Restore),
            "external_observed" => Ok(Self::ExternalObserved),
            "staged_commit" => Ok(Self::StagedCommit),
            other => Err(VoomError::database(format!(
                "file_versions.produced_by {other:?} not in vocab"
            ))),
        }
    }

    /// True for producers that the identity repository allows to leave
    /// `produced_from_version_id` NULL. Audio sidecar staged commits
    /// use a narrower artifact repository helper instead.
    #[must_use]
    pub const fn allows_null_parent(self) -> bool {
        matches!(self, Self::Ingest | Self::ExternalObserved)
    }
}

/// `identity_evidence.target_type` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityEvidenceTarget {
    MediaWork,
    MediaVariant,
    AssetBundle,
    FileAsset,
    FileVersion,
    FileLocation,
}

impl IdentityEvidenceTarget {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MediaWork => "media_work",
            Self::MediaVariant => "media_variant",
            Self::AssetBundle => "asset_bundle",
            Self::FileAsset => "file_asset",
            Self::FileVersion => "file_version",
            Self::FileLocation => "file_location",
        }
    }

    pub(super) fn parse(s: &str) -> Result<Self, VoomError> {
        match s {
            "media_work" => Ok(Self::MediaWork),
            "media_variant" => Ok(Self::MediaVariant),
            "asset_bundle" => Ok(Self::AssetBundle),
            "file_asset" => Ok(Self::FileAsset),
            "file_version" => Ok(Self::FileVersion),
            "file_location" => Ok(Self::FileLocation),
            other => Err(VoomError::database(format!(
                "identity_evidence.target_type {other:?} not in vocab"
            ))),
        }
    }
}

/// Physical-object proof captured by the watcher at the discovered
/// path. Persisted on the resulting `file_locations` row so future
/// rename reconciliation can prove same-physical-object identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationProof {
    LocalFileIdGeneration {
        file_id: u128,
        generation: u64,
    },
    ObjectStoreVersion {
        bucket: String,
        key: String,
        version_id: String,
    },
}

impl LocationProof {
    pub(crate) fn proof_kind(&self) -> &'static str {
        match self {
            Self::LocalFileIdGeneration { .. } => "file_id_generation",
            Self::ObjectStoreVersion { .. } => "object_version_id",
        }
    }

    pub(crate) fn proof_value(&self) -> String {
        match self {
            Self::LocalFileIdGeneration {
                file_id,
                generation,
            } => serde_json::json!({ "file_id": file_id.to_string(), "generation": generation })
                .to_string(),
            Self::ObjectStoreVersion {
                bucket,
                key,
                version_id,
            } => serde_json::json!({
                "bucket": bucket,
                "key": key,
                "version_id": version_id,
            })
            .to_string(),
        }
    }
}

/// Caller's alias-attach proof. Carries the prior live location's
/// id and the same-physical-object identifier the watcher captured at
/// the new path; the repo cross-checks both against the prior
/// location's stored `(proof_kind, proof_value)` and the
/// `FileVersion`'s hash/size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasProof {
    LocalFileIdGeneration {
        file_id: u128,
        generation: u64,
        prior_location_id: FileLocationId,
    },
    ObjectStoreVersion {
        bucket: String,
        key: String,
        version_id: String,
        prior_location_id: FileLocationId,
    },
}

/// Proof required to reconcile a same-physical-object rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameProof {
    LocalFileIdGeneration {
        prior_location_id: FileLocationId,
        storage_root_id: StorageRootId,
        provider_relative_locator: ProviderRelativeLocator,
        file_id: u128,
        generation: u64,
        prior_path_missing: bool,
    },
    ObjectStoreVersion {
        prior_location_id: FileLocationId,
        storage_root_id: StorageRootId,
        provider_relative_locator: ProviderRelativeLocator,
        bucket: String,
        key: String,
        version_id: String,
        prior_key_missing: bool,
    },
}
