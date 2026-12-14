//! Deterministic starter presets, local SQLite WAL + FTS5 sample search, and CLAP/VST3 plugin
//! catalog providers.

use std::sync::{Arc, Mutex, MutexGuard};

use isor_catalog::{CatalogError, SampleCatalogDb};
use isor_protocol::{
    CatalogSearchPluginsArgs, CatalogSearchPluginsResult, CatalogSearchSamplesArgs,
    CatalogSearchSamplesResult, CoreFxKind, CoreInstrumentKind, FormatError,
    ListStarterPresetsArgs, ListStarterPresetsResult, PluginFormatFilter, PluginSearchKind,
    PluginSearchMatch, SampleSearchMatch, StarterPresetCategory, StarterPresetDescriptor,
};
use isor_score::CANONICAL_GROOVES;

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Catalog backing `catalog.list_starter_presets`, `catalog.search_samples`,
/// and `catalog.search_plugins`.
///
/// When attached to a live [`SampleCatalogDb`], `search_samples` queries SQLite WAL + FTS5
/// first whenever user-indexed samples exist (returning full acoustic metadata), and falls
/// back cleanly to built-in studio samples when the user catalog is empty or unavailable.
#[derive(Clone)]
pub struct McpCatalogStore {
    catalog_db: Option<Arc<Mutex<SampleCatalogDb>>>,
    samples: Vec<SampleCatalogRecord>,
    plugins: Vec<PluginSearchMatch>,
}

impl std::fmt::Debug for McpCatalogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpCatalogStore")
            .field("has_catalog_db", &self.catalog_db.is_some())
            .field("builtin_sample_count", &self.samples.len())
            .field("plugin_count", &self.plugins.len())
            .finish()
    }
}

#[derive(Clone, Debug)]
struct SampleCatalogRecord {
    sample_id: String,
    name: String,
    path: String,
    category: String,
    bpm: Option<f64>,
    key: Option<String>,
    tags: String,
}

impl Default for McpCatalogStore {
    fn default() -> Self {
        Self::with_builtin_defaults()
    }
}

impl McpCatalogStore {
    /// Creates a catalog pre-populated with canonical studio samples and reference CLAP/VST3 descriptors.
    #[must_use]
    pub fn with_builtin_defaults() -> Self {
        let samples = vec![
            SampleCatalogRecord {
                sample_id: "smp_kick_boombap_01".to_owned(),
                name: "Dusty Vinyl Kick 01".to_owned(),
                path: "library/drums/dusty_vinyl_kick_01.wav".to_owned(),
                category: "drums".to_owned(),
                bpm: Some(88.0),
                key: Some("F".to_owned()),
                tags: "kick drum boombap punchy vinyl low".to_owned(),
            },
            SampleCatalogRecord {
                sample_id: "smp_snare_crisp_02".to_owned(),
                name: "Crisp Rim Snare 02".to_owned(),
                path: "library/drums/crisp_rim_snare_02.wav".to_owned(),
                category: "drums".to_owned(),
                bpm: Some(90.0),
                key: None,
                tags: "snare rim drum boombap tight".to_owned(),
            },
            SampleCatalogRecord {
                sample_id: "smp_hihat_loop_88".to_owned(),
                name: "Swung Closed Hat Top 88".to_owned(),
                path: "library/loops/swung_hat_top_88.wav".to_owned(),
                category: "loops".to_owned(),
                bpm: Some(88.0),
                key: None,
                tags: "hihat hat loop percussion swing groove".to_owned(),
            },
            SampleCatalogRecord {
                sample_id: "smp_rhodes_chord_fm9".to_owned(),
                name: "Warm Suitcase Rhodes Fm9".to_owned(),
                path: "library/keys/warm_suitcase_rhodes_fm9.wav".to_owned(),
                category: "keys".to_owned(),
                bpm: Some(86.0),
                key: Some("Fm".to_owned()),
                tags: "rhodes keys electric piano lofi warm chord".to_owned(),
            },
            SampleCatalogRecord {
                sample_id: "smp_bass_sub808_f".to_owned(),
                name: "Deep Analog 808 Sub F1".to_owned(),
                path: "library/bass/deep_analog_808_sub_f1.wav".to_owned(),
                category: "bass".to_owned(),
                bpm: Some(88.0),
                key: Some("F".to_owned()),
                tags: "808 sub bass analog mono hiphop".to_owned(),
            },
            SampleCatalogRecord {
                sample_id: "smp_atmos_rain_vinyl".to_owned(),
                name: "Midnight Rain & Vinyl Texture".to_owned(),
                path: "library/fx/midnight_rain_vinyl.wav".to_owned(),
                category: "fx".to_owned(),
                bpm: Some(88.0),
                key: Some("Fm".to_owned()),
                tags: "atmos texture vinyl rain ambience loop lofi".to_owned(),
            },
        ];

        let mut plugins = Vec::new();
        let builtin_plugins = [
            (
                "clap:org.surge-synth-team.surge-xt",
                "Surge XT",
                "Surge Synth Team",
                PluginSearchKind::Instrument,
                PluginFormatFilter::Clap,
                vec![
                    "filter_cutoff",
                    "filter_resonance",
                    "osc1_morph",
                    "amp_release",
                ],
            ),
            (
                "clap:com.u-he.diva",
                "Diva",
                "u-he",
                PluginSearchKind::Instrument,
                PluginFormatFilter::Clap,
                vec!["vcf_cutoff", "vcf_emphasis", "env2_decay", "detune"],
            ),
            (
                "vst3:com.vital.audio.vital",
                "Vital",
                "Vital Audio",
                PluginSearchKind::Instrument,
                PluginFormatFilter::Vst3,
                vec!["macro_1", "filter_1_cutoff", "osc_1_frame", "chorus_mix"],
            ),
            (
                "clap:com.fabfilter.pro-q-3",
                "Pro-Q 3",
                "FabFilter",
                PluginSearchKind::Effect,
                PluginFormatFilter::Clap,
                vec!["band1_freq_hz", "band1_gain_db", "band1_q", "output_gain"],
            ),
            (
                "vst3:com.valhalladsp.vintageverb",
                "ValhallaVintageVerb",
                "Valhalla DSP",
                PluginSearchKind::Effect,
                PluginFormatFilter::Vst3,
                vec!["mix", "decay_s", "pre_delay_ms", "high_cut_hz"],
            ),
        ];

        for (wire_id, name, vendor, kind, format, params) in builtin_plugins {
            if let Ok(entry) = serde_json::from_value::<PluginSearchMatch>(serde_json::json!({
                "wire_id": wire_id,
                "name": name,
                "vendor": vendor,
                "kind": kind,
                "format": format,
                "key_params": params,
            })) {
                plugins.push(entry);
            }
        }

        Self {
            catalog_db: None,
            samples,
            plugins,
        }
    }

    /// Creates a catalog backed by a live shared SQLite WAL + FTS5 [`SampleCatalogDb`],
    /// retaining built-in studio samples as fallback when the user catalog is empty.
    #[must_use]
    pub fn with_catalog_db(db: Arc<Mutex<SampleCatalogDb>>) -> Self {
        let mut store = Self::with_builtin_defaults();
        store.catalog_db = Some(db);
        store
    }

    /// Attempts to open the default user catalog (`SampleCatalogDb::open_default()`) and
    /// falls back cleanly to built-in defaults if the default DB path cannot be opened.
    #[must_use]
    pub fn with_default_catalog() -> Self {
        match SampleCatalogDb::open_default() {
            Ok(db) => Self::with_catalog_db(Arc::new(Mutex::new(db))),
            Err(_) => Self::with_builtin_defaults(),
        }
    }

    /// Returns the attached live [`SampleCatalogDb`] handle, if configured.
    #[must_use]
    pub fn catalog_db(&self) -> Option<&Arc<Mutex<SampleCatalogDb>>> {
        self.catalog_db.as_ref()
    }

    pub fn list_starter_presets(
        &self,
        args: &ListStarterPresetsArgs,
    ) -> Result<ListStarterPresetsResult, FormatError> {
        let filter = args.category.unwrap_or(StarterPresetCategory::All);
        let mut all = Vec::with_capacity(16);

        if matches!(
            filter,
            StarterPresetCategory::All | StarterPresetCategory::Instrument
        ) {
            all.push(StarterPresetDescriptor::new(
                "preset.inst.drum.boombap",
                "BoomBap Studio Kit",
                StarterPresetCategory::Instrument,
                Some(CoreInstrumentKind::Drum.wire_id().to_owned()),
                "16-pad acoustic/vinyl drum sampler with hi-hat choke group.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.inst.keys.rhodes",
                "Suitcase Rhodes",
                StarterPresetCategory::Instrument,
                Some(CoreInstrumentKind::Keys.wire_id().to_owned()),
                "Warm multi-sampled electric piano with subtle tremolo.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.inst.keys.piano",
                "Studio Grand Piano",
                StarterPresetCategory::Instrument,
                Some(CoreInstrumentKind::Keys.wire_id().to_owned()),
                "Balanced stereo SFZ grand piano for chords and toplines.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.inst.poly.sub808",
                "Sub 808 Mono/Poly",
                StarterPresetCategory::Instrument,
                Some(CoreInstrumentKind::Poly.wire_id().to_owned()),
                "24dB ladder low-pass sub synth tailored for C1..C3 basslines.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.inst.loop.atmos",
                "Tempo-Locked Atmos Loop",
                StarterPresetCategory::Instrument,
                Some(CoreInstrumentKind::Loop.wire_id().to_owned()),
                "Bar-synced stereo texture loop player with crossfade looping.",
            )?);
        }

        if matches!(
            filter,
            StarterPresetCategory::All | StarterPresetCategory::Fx
        ) {
            all.push(StarterPresetDescriptor::new(
                "preset.fx.eq4.clean_cut",
                "Clean Low-Cut Parametric EQ",
                StarterPresetCategory::Fx,
                Some(CoreFxKind::ParametricEq4.wire_id().to_owned()),
                "4-band zero-delay feedback EQ removing low-end mud.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.fx.comp.bus_glue",
                "Punchy Bus & Sidechain Comp",
                StarterPresetCategory::Fx,
                Some(CoreFxKind::SidechainComp.wire_id().to_owned()),
                "Smooth RMS/peak compressor supporting internal or external key.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.fx.sat.warm_tape",
                "2x Oversampled Warm Tape",
                StarterPresetCategory::Fx,
                Some(CoreFxKind::TapeSaturator.wire_id().to_owned()),
                "Asymmetric harmonic saturation adding analog density.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.fx.mod_delay.dotted8",
                "Dotted-Eighth Chorus Delay",
                StarterPresetCategory::Fx,
                Some(CoreFxKind::ChorusDelay.wire_id().to_owned()),
                "Stereo modulated chorus feeding BPM-locked ping-pong delay.",
            )?);
            all.push(StarterPresetDescriptor::new(
                "preset.fx.reverb.lush_hall",
                "Lush 8-Branch FDN Reverb",
                StarterPresetCategory::Fx,
                Some(CoreFxKind::LushReverb.wire_id().to_owned()),
                "Wide dark hall reverb with pre-delay and high-damping.",
            )?);
        }

        if matches!(
            filter,
            StarterPresetCategory::All | StarterPresetCategory::Groove
        ) {
            for &groove in &CANONICAL_GROOVES {
                all.push(StarterPresetDescriptor::new(
                    format!("preset.groove.{groove}"),
                    format!("Groove: {groove}"),
                    StarterPresetCategory::Groove,
                    None,
                    format!("Deterministic 960-PPQ groove pocket template '{groove}'."),
                )?);
            }
        }

        serde_json::from_value(serde_json::json!({ "presets": all })).map_err(|_| {
            FormatError::InvalidToolArguments {
                field: "catalog.list_starter_presets",
                reason: "failed to assemble starter preset catalog",
            }
        })
    }

    pub fn search_samples(
        &self,
        args: &CatalogSearchSamplesArgs,
    ) -> Result<CatalogSearchSamplesResult, FormatError> {
        if let Some(ref db_arc) = self.catalog_db {
            let db = lock_unpoisoned(db_arc);
            match db.sample_count() {
                Ok(count) if count > 0 => {
                    return db.search_mcp(args).map_err(|err| match err {
                        CatalogError::Format(fmt) => fmt,
                        _ => FormatError::InvalidToolArguments {
                            field: "catalog.search_samples",
                            reason: "failed to query local sample catalog database",
                        },
                    });
                }
                Ok(_) | Err(_) => {
                    // User catalog is empty or unavailable; fall back cleanly to built-in samples.
                }
            }
        }
        self.search_builtin_samples(args)
    }

    fn search_builtin_samples(
        &self,
        args: &CatalogSearchSamplesArgs,
    ) -> Result<CatalogSearchSamplesResult, FormatError> {
        let q_lower = args.query.to_ascii_lowercase();
        let terms: Vec<&str> = q_lower
            .split_whitespace()
            .filter(|t| !t.is_empty() && *t != "*")
            .collect();
        let cat_filter = args.category.as_ref().map(|c| c.to_ascii_lowercase());
        let key_filter = args.target_key.as_ref().map(|k| k.to_ascii_lowercase());

        let mut scored: Vec<(f32, &SampleCatalogRecord)> = Vec::new();
        for rec in &self.samples {
            if let Some(ref cat) = cat_filter
                && !rec.category.eq_ignore_ascii_case(cat)
            {
                continue;
            }

            let hay_name = rec.name.to_ascii_lowercase();
            let hay_cat = rec.category.to_ascii_lowercase();
            let mut score = 0.0_f32;
            if terms.is_empty() {
                score += 1.0;
            } else {
                for term in &terms {
                    if hay_name.contains(term) {
                        score += 3.0;
                    }
                    if rec.tags.contains(term) {
                        score += 2.0;
                    }
                    if hay_cat.contains(term) {
                        score += 1.5;
                    }
                }
            }
            if score <= 0.0 {
                continue;
            }

            if let (Some(target_bpm), Some(rec_bpm)) = (args.target_bpm, rec.bpm) {
                let diff = (target_bpm - rec_bpm).abs() as f32;
                score += (2.0 - (diff / 10.0)).max(0.0);
            }
            if let (Some(target_k), Some(rec_k)) = (key_filter.as_deref(), rec.key.as_deref())
                && rec_k.to_ascii_lowercase().starts_with(target_k)
            {
                score += 1.5;
            }
            scored.push((score, rec));
        }

        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| a.1.sample_id.cmp(&b.1.sample_id))
        });

        let mut matches = Vec::with_capacity(scored.len().min(args.limit));
        for (score, rec) in scored.into_iter().take(args.limit) {
            let m: SampleSearchMatch = serde_json::from_value(serde_json::json!({
                "sample_id": rec.sample_id,
                "name": rec.name,
                "path": rec.path,
                "category": rec.category,
                "bpm": rec.bpm,
                "key": rec.key,
                "score": score,
            }))
            .map_err(|_| FormatError::InvalidToolArguments {
                field: "catalog.search_samples",
                reason: "failed to construct validated sample search match",
            })?;
            matches.push(m);
        }

        serde_json::from_value(serde_json::json!({ "matches": matches })).map_err(|_| {
            FormatError::InvalidToolArguments {
                field: "catalog.search_samples",
                reason: "failed to construct sample search result",
            }
        })
    }

    pub fn search_plugins(
        &self,
        args: &CatalogSearchPluginsArgs,
    ) -> Result<CatalogSearchPluginsResult, FormatError> {
        let q_lower = args.query.trim().to_ascii_lowercase();
        let match_all = q_lower == "*";

        let matches: Vec<PluginSearchMatch> = self
            .plugins
            .iter()
            .filter(|p| {
                if p.kind != args.kind {
                    return false;
                }
                if let Some(fmt) = args.format
                    && p.format != fmt
                {
                    return false;
                }
                if match_all {
                    return true;
                }
                p.name.to_ascii_lowercase().contains(&q_lower)
                    || p.vendor.to_ascii_lowercase().contains(&q_lower)
                    || p.wire_id.to_ascii_lowercase().contains(&q_lower)
                    || p.key_params
                        .iter()
                        .any(|kp| kp.to_ascii_lowercase().contains(&q_lower))
            })
            .cloned()
            .collect();

        serde_json::from_value(serde_json::json!({ "matches": matches })).map_err(|_| {
            FormatError::InvalidToolArguments {
                field: "catalog.search_plugins",
                reason: "failed to construct plugin search result",
            }
        })
    }
}
