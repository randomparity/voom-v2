#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spanned<T> {
    pub value: T,
    pub span: crate::SourceSpan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PolicyAst {
    pub name: Spanned<String>,
    pub extends: Option<Spanned<String>>,
    pub metadata: Vec<SettingAst>,
    pub config: Vec<SettingAst>,
    pub phases: Vec<PhaseAst>,
    pub unknown_top_level: Vec<StatementAst>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhaseAst {
    pub name: Spanned<String>,
    pub controls: Vec<StatementAst>,
    pub operations: Vec<StatementAst>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingAst {
    pub key: Spanned<String>,
    pub value: ExprAst,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprAst {
    String(Spanned<String>),
    Identifier(Spanned<String>),
    Number(Spanned<String>),
    Boolean(Spanned<bool>),
    List {
        values: Vec<ExprAst>,
        span: crate::SourceSpan,
    },
    FieldPath(Spanned<String>),
    /// `{ "name": "value" … }`, only as the value of `encoder_options` and `quality_target`.
    Map {
        entries: Vec<(Spanned<String>, Spanned<String>)>,
        span: crate::SourceSpan,
    },
}

impl ExprAst {
    /// The options of an [`ENCODER_OPTIONS`] block.
    ///
    /// # Errors
    /// Returns `Err` when this is not a block, or when it sets an option twice.
    pub(crate) fn encoder_options(&self) -> Result<voom_core::EncoderOptions, String> {
        let Self::Map { entries, .. } = self else {
            return Err(format!("{ENCODER_OPTIONS} must be a block"));
        };
        voom_core::EncoderOptions::from_pairs(
            entries
                .iter()
                .map(|(name, value)| (name.value.clone(), value.value.clone())),
        )
    }

    /// The target of a [`QUALITY_TARGET`] block.
    ///
    /// # Errors
    /// Returns `Err` when this is not a block, or when its settings make no target.
    pub(crate) fn quality_target(
        &self,
        on_conflict: voom_core::OnConflict,
    ) -> Result<voom_core::QualityTarget, String> {
        let Self::Map { entries, .. } = self else {
            return Err(format!("{QUALITY_TARGET} must be a block"));
        };
        let mut values = std::collections::BTreeMap::new();
        for (name, value) in entries {
            let name = name.value.as_str();
            if !voom_core::QualityTarget::KEYS.contains(&name) {
                return Err(format!("unknown {QUALITY_TARGET} setting `{name}`"));
            }
            if values.insert(name, &value.value).is_some() {
                return Err(format!("duplicate {QUALITY_TARGET} setting `{name}`"));
            }
        }
        voom_core::QualityTarget::from_text(
            |name| values.get(name).map(|value| (*value).clone()),
            on_conflict,
        )
    }
}

/// The settings whose value is a block.
pub(crate) const ENCODER_OPTIONS: &str = "encoder_options";
pub(crate) const QUALITY_TARGET: &str = "quality_target";

#[derive(Debug, Clone, PartialEq)]
pub enum StatementAst {
    Raw {
        keyword: Spanned<String>,
        text: String,
        span: crate::SourceSpan,
    },
    Block {
        keyword: Spanned<String>,
        name: Option<Spanned<String>>,
        statements: Vec<StatementAst>,
        span: crate::SourceSpan,
    },
    /// A `transcode ... { key: value ... }` statement whose brace body is a list
    /// of typed settings (reusing the metadata `SettingAst` form), not nested
    /// statements.
    TranscodeInline {
        keyword: Spanned<String>,
        /// The header text before the `{`, e.g. `transcode video to av1`.
        header: String,
        settings: Vec<SettingAst>,
        span: crate::SourceSpan,
    },
    /// A `synthesize audio from <track-filter> { codec … channels … }`
    /// statement. The brace body is a list of space-separated `key value`
    /// pairs (not colon settings): `codec aac`, `channels 2`. The header holds
    /// everything before the `{`, e.g. `synthesize audio from codec in ["eac3"]`.
    SynthesizeInline {
        keyword: Spanned<String>,
        header: String,
        settings: Vec<SettingAst>,
        span: crate::SourceSpan,
    },
}

impl StatementAst {
    #[must_use]
    pub const fn span(&self) -> crate::SourceSpan {
        match self {
            Self::Raw { span, .. }
            | Self::Block { span, .. }
            | Self::TranscodeInline { span, .. }
            | Self::SynthesizeInline { span, .. } => *span,
        }
    }

    #[must_use]
    pub const fn keyword(&self) -> &Spanned<String> {
        match self {
            Self::Raw { keyword, .. }
            | Self::Block { keyword, .. }
            | Self::TranscodeInline { keyword, .. }
            | Self::SynthesizeInline { keyword, .. } => keyword,
        }
    }
}

#[cfg(test)]
#[path = "ast_test.rs"]
mod tests;
