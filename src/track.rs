//! Track descriptions (turns with names, direction and tightness, straights, sectors, pit lane,
//! optional pit time-loss) from Bono's bundled layout-centric catalog (`assets/tracks/`), with an
//! optional per-user override folder (`<pref_path>/track_overrides/`).
//!
//! Each physical circuit layout lives in a single normalized-fraction JSON file under `layouts/`,
//! shared across simulators (`lmu`, `iracing`, `rrre`) via `manifest.json` aliases and validated
//! against the session's lap length. Where a simulator's start/finish line differs from the
//! layout's origin, the engineer tool lines the turns up with the car's laps (`calibrate`).

use crate::{sim::Sim, sqlite::pool::Pool, task::Task};
use anyhow::Context;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Deserializer};
use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Mutex};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// Where the engineer tool reads the session's track description: next to the database.
pub const TRACK_FILE: &str = "track.json";

/// Maximum relative difference between a layout's nominal length and the simulator's reported lap
/// length. Real-world centerline vs. simulator racing-line lengths routinely differ by 1–4%, while
/// distinct layouts at the same venue differ by 15–55%.
const SAME_LAYOUT: f64 = 0.06;

/// One simulator's track descriptions: the last lookup is kept so repeated polls cost nothing.
pub struct TrackData {
    sim: &'static str,
    /// `(track_name, rounded_length_m)` last looked up and its resolved description (`None`: no
    /// catalog entry matched).
    last: Option<((String, Option<i64>), Option<Arc<serde_json::Value>>)>,
}

impl TrackData {
    #[inline]
    pub fn new(sim: &'static str) -> Self {
        Self { sim, last: None }
    }

    /// The description of the simulator's track from Bono's track catalog (or user override
    /// folder); `None` when the catalog hasn't got a matching layout. `sim` is the simulator's id
    /// (e.g. `"lmu"`, `"iracing"`, `"rrre"`); `name` is the track as the simulator reports it,
    /// matched ignoring case, accents, and punctuation; `length` is its lap length in metres.
    /// The returned description carries `source_track`: the `name` it was resolved for.
    pub async fn get(
        &mut self,
        manifest: &mut Manifest,
        name: &str,
        length: Option<f64>,
    ) -> anyhow::Result<Option<Arc<serde_json::Value>>> {
        let valid_len = valid_length(length);
        let cache_key = (name.to_owned(), valid_len.map(|l| l.round() as i64));
        if let Some((last, track)) = &self.last
            && *last == cache_key
        {
            return Ok(track.clone());
        }

        let track = manifest
            .track(self.sim, name, valid_len)
            .await?
            .map(|mut track| {
                if let Some(obj) = track.as_object_mut() {
                    obj.insert("source_track".into(), name.into());
                    if let Some(len) = valid_len {
                        obj.insert("length".into(), len.into());
                    }
                }
                Arc::new(track)
            });

        self.last = Some((cache_key, track.clone()));
        Ok(track)
    }

    /// Saves the description of the session's track as `track.json` in `dir` (next to the
    /// database), where the engineer tool reads it; without one, removes the file so a
    /// description left from another track isn't used.
    pub async fn save(track: Option<&serde_json::Value>, dir: &Path) -> std::io::Result<()> {
        let path = dir.join(TRACK_FILE);
        match track {
            Some(track) => write_whole(&path, &serde_json::to_vec_pretty(track)?).await,
            None => match tokio::fs::remove_file(&path).await {
                Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }
}

/// Keeps `track.json` next to the running simulator's database describing its session's track,
/// for the engineer tool: looks every few seconds at the session's track, and when it changes
/// (or the database moved), resolves its description from the catalog and saves it.
pub struct TrackSync {
    manifest: Arc<Mutex<Manifest>>,
    task: Option<Task<anyhow::Result<Option<SyncResult>>>>,
    next_check: Instant,
    /// The database folder and track `track.json` was last synced for.
    synced: Option<Synced>,
}

type Synced = (PathBuf, String, Option<i64>);

struct SyncResult {
    synced: Synced,
    found: bool,
}

impl TrackSync {
    /// How often the session's track is looked at.
    const CHECK_INTERVAL: Duration = Duration::from_secs(5);
    /// How long after a failure before trying again.
    const RETRY_INTERVAL: Duration = Duration::from_secs(60);

    pub async fn new(assets_path: &Path, pref_path: &Path) -> Self {
        let manifest = Manifest::new(
            assets_path.join("tracks"),
            Some(pref_path.join("track_overrides")),
        );
        Self {
            manifest: Arc::new(Mutex::new(manifest)),
            task: None,
            next_check: Instant::now(),
            synced: None,
        }
    }

    /// Called every frame with the running simulator, if any.
    pub fn update(&mut self, rt: &Handle, sim: Option<&mut Sim>) {
        if let Some(task) = &mut self.task {
            let Some(result) = task.update(rt) else {
                return;
            };
            self.task = None;
            match result {
                Ok(Some(res)) => {
                    if res.found {
                        log::info!("Track description saved for {}", res.synced.1);
                    } else {
                        log::info!("No track description for {}", res.synced.1);
                    }
                    self.synced = Some(res.synced);
                }
                Ok(None) => {}
                Err(e) => {
                    log::warn!("Error getting the track's description: {e:#}");
                    self.next_check = Instant::now() + Self::RETRY_INTERVAL;
                }
            }
        }

        if Instant::now() < self.next_check {
            return;
        }
        self.next_check = Instant::now() + Self::CHECK_INTERVAL;

        let Some(sim) = sim else {
            return;
        };
        let track_data = sim.track_data().clone();
        let Some(db) = sim.database().cloned() else {
            return;
        };
        self.task = Some(Task::spawn(sync(
            db,
            track_data,
            self.manifest.clone(),
            self.synced.clone(),
        )));
    }
}

/// Saves the description of the session's track next to the database, unless it was already
/// synced there (`synced`). Returns the synced key and whether a description was found.
async fn sync(
    db: Pool,
    track_data: Arc<Mutex<TrackData>>,
    manifest: Arc<Mutex<Manifest>>,
    synced: Option<Synced>,
) -> anyhow::Result<Option<SyncResult>> {
    let dir = db
        .database()
        .path()
        .parent()
        .context("The database has no folder")?
        .to_owned();

    let conn = db.get().await?;
    let session = conn
        .run(|conn| {
            conn.query_row(
                "SELECT track, track_length FROM session WHERE track IS NOT NULL ORDER BY id DESC \
                 LIMIT 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?)),
            )
            .optional()
        })
        .await?;
    drop(conn);

    // No session yet
    let Some((name, length)) = session else {
        return Ok(None);
    };
    let key = (dir, name, rounded_length(length));
    if synced.as_ref() == Some(&key) {
        return Ok(None);
    }

    let track = {
        let mut track_data = track_data.lock().await;
        let mut manifest = manifest.lock().await;
        track_data.get(&mut manifest, &key.1, length).await?
    };
    TrackData::save(track.as_deref(), &key.0).await?;
    Ok(Some(SyncResult {
        synced: key,
        found: track.is_some(),
    }))
}

/// Local track catalog backed by an optional user override directory followed by Bono's bundled
/// `assets/tracks/` directory.
pub struct Manifest {
    roots: Vec<CatalogRoot>,
}

struct CatalogRoot {
    dir: PathBuf,
    /// `None` = not loaded yet; `Some(None)` = no manifest in this root; `Some(Some(_))` = loaded.
    manifest: Option<Option<ManifestBody>>,
}

impl Manifest {
    pub fn new(bundled_dir: PathBuf, override_dir: Option<PathBuf>) -> Self {
        let mut roots = Vec::new();
        if let Some(dir) = override_dir {
            roots.push(CatalogRoot {
                dir,
                manifest: None,
            });
        }
        roots.push(CatalogRoot {
            dir: bundled_dir,
            manifest: None,
        });
        Self { roots }
    }

    /// Resolves a simulator's track from the first root containing a valid matching layout.
    async fn track(
        &mut self,
        sim: &str,
        name: &str,
        length: Option<f64>,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        for root in &mut self.roots {
            if let Some(track) = root.find_track(sim, name, length).await? {
                return Ok(Some(track));
            }
        }
        Ok(None)
    }
}

impl CatalogRoot {
    async fn load_manifest(&mut self) -> anyhow::Result<Option<&ManifestBody>> {
        if self.manifest.is_none() {
            let path = self.dir.join("manifest.json");
            match tokio::fs::read(&path).await {
                Ok(bytes) => match serde_json::from_slice::<ManifestBody>(&bytes) {
                    Ok(body) => self.manifest = Some(Some(body)),
                    Err(e) => {
                        log::warn!("Track catalog manifest {} isn't valid: {e}", path.display());
                        self.manifest = Some(None);
                    }
                },
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.manifest = Some(None);
                }
                Err(e) => {
                    log::warn!(
                        "Could not read track catalog manifest {}: {e}",
                        path.display()
                    );
                    self.manifest = Some(None);
                }
            }
        }
        Ok(self.manifest.as_ref().and_then(Option::as_ref))
    }

    async fn find_track(
        &mut self,
        sim: &str,
        name: &str,
        length: Option<f64>,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        let candidates: Vec<(String, Option<f64>)> = {
            let Some(body) = self.load_manifest().await? else {
                return Ok(None);
            };
            body.find_candidates(sim, name, length)
                .into_iter()
                .map(|(rel, len)| (rel, len))
                .collect()
        };

        for (rel_path, entry_len) in candidates {
            let Some(relative) = safe_relative(&rel_path) else {
                log::warn!("Skipping invalid track catalog path: {rel_path:?}");
                continue;
            };
            let file = self.dir.join(relative);
            let bytes = match tokio::fs::read(&file).await {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    log::warn!("Track catalog layout missing: {}", file.display());
                    continue;
                }
                Err(e) => {
                    log::warn!(
                        "Could not read track catalog layout {}: {e}",
                        file.display()
                    );
                    continue;
                }
            };
            let track: serde_json::Value = match serde_json::from_slice(&bytes) {
                Ok(track) => track,
                Err(e) => {
                    log::warn!("Invalid track JSON in {}: {e}", file.display());
                    continue;
                }
            };

            let layout_len = track
                .get("length")
                .and_then(serde_json::Value::as_f64)
                .filter(|l| l.is_finite() && *l > 0.0)
                .or_else(|| entry_len.filter(|l| l.is_finite() && *l > 0.0));

            if let (Some(sim_len), Some(cat_len)) = (length, layout_len)
                && (cat_len - sim_len).abs() / sim_len > SAME_LAYOUT
            {
                log::warn!(
                    "Not using {rel_path} for {name}: layout is {cat_len:.0} m, session lap is \
                     {sim_len:.0} m (different layout?)"
                );
                continue;
            }
            return Ok(Some(track));
        }

        Ok(None)
    }
}

#[derive(Deserialize)]
struct ManifestBody {
    #[serde(default)]
    tracks: HashMap<String, Vec<ManifestTrack>>,
}

impl ManifestBody {
    /// Matching candidate layout paths (relative to the catalog root), ordered with closest
    /// nominal length first when `length` is known.
    fn find_candidates(
        &self,
        sim: &str,
        name: &str,
        length: Option<f64>,
    ) -> Vec<(String, Option<f64>)> {
        let normalized = normalize(name);
        let Some(entries) = self.tracks.get(sim) else {
            return Vec::new();
        };
        let mut matched: Vec<(String, Option<f64>)> = entries
            .iter()
            .filter(|track| track.track_name == normalized || track.track_id == normalized)
            .filter_map(|track| Some((track.resolved_path()?, track.length)))
            .collect();

        if let Some(sim_len) = length.filter(|l| l.is_finite() && *l > 0.0)
            && matched.len() > 1
        {
            matched.sort_by(|a, b| {
                let da = a.1.map_or(f64::INFINITY, |l| (l - sim_len).abs());
                let db = b.1.map_or(f64::INFINITY, |l| (l - sim_len).abs());
                da.total_cmp(&db)
            });
        }
        matched
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestTrack {
    #[serde(default, deserialize_with = "normalized")]
    pub track_name: String,
    #[serde(default, deserialize_with = "normalized")]
    pub track_id: String,
    #[serde(default)]
    pub layout: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub length: Option<f64>,
}

impl ManifestTrack {
    fn resolved_path(&self) -> Option<String> {
        if !self.layout.is_empty() {
            Some(format!("layouts/{}.json", self.layout))
        } else if !self.path.is_empty() {
            Some(self.path.clone())
        } else {
            None
        }
    }
}

fn normalized<'de, D>(d: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(normalize(&String::deserialize(d)?))
}

/// A name for matching: lower case, accents dropped, anything but letters and digits as single
/// spaces.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;

    for c in s.nfd() {
        // É -> E + U+0301; drop the accent.
        if is_combining_mark(c) {
            continue;
        }
        // Latin-1 letters NFD leaves alone.
        let c = match c {
            'Æ' | 'æ' => 'a',
            'Ð' | 'ð' => 'd',
            'Ø' | 'ø' => 'o',
            'Þ' | 'þ' => 't',
            'ß' => 's',
            c => c,
        };
        if c.is_ascii_alphanumeric() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c.to_ascii_lowercase());
        } else {
            // ASCII punctuation, ×, ÷, and anything that didn't reduce to ASCII.
            space = true;
        }
    }

    out
}

fn valid_length(length: Option<f64>) -> Option<f64> {
    length.filter(|l| l.is_finite() && *l > 0.0)
}

fn rounded_length(length: Option<f64>) -> Option<i64> {
    valid_length(length).map(|l| l.round() as i64)
}

/// The data's path as a relative path, refusing anything that would leave the catalog folder.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    let mut relative = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

/// Writes a file whole, through a temporary one, so a reader never sees half of it.
async fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    tokio::fs::write(&part, bytes).await?;
    tokio::fs::rename(&part, path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_body() -> ManifestBody {
        serde_json::from_value(serde_json::json!({
            "tracks": {
                "lmu": [
                    {
                        "trackName": "Autódromo José Carlos Pace",
                        "trackId": "interlagos",
                        "layout": "interlagos-gp"
                    },
                    {"trackName": "Circuit de la Sarthe", "layout": "le-mans-sarthe"},
                    {"trackName": "No file"}
                ]
            }
        }))
        .unwrap()
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(
            normalize("Autódromo José Carlos Pace"),
            "autodromo jose carlos pace"
        );
        assert_eq!(
            normalize("  Spa-Francorchamps (2024)!"),
            "spa francorchamps 2024"
        );
        assert_eq!(
            normalize("Nürburgring Nordschleife"),
            "nurburgring nordschleife"
        );
        assert_eq!(normalize("Øresund"), "oresund");
    }

    #[test]
    fn finds_tracks_by_name_or_id() {
        let manifest = manifest_body();
        assert_eq!(
            manifest.find_candidates("lmu", "AUTODROMO JOSE CARLOS PACE", None),
            vec![("layouts/interlagos-gp.json".to_owned(), None)]
        );
        assert_eq!(
            manifest.find_candidates("lmu", "Interlagos", None),
            vec![("layouts/interlagos-gp.json".to_owned(), None)]
        );
        assert_eq!(
            manifest.find_candidates("lmu", "circuit de la sarthe", None),
            vec![("layouts/le-mans-sarthe.json".to_owned(), None)]
        );
        assert!(manifest.find_candidates("lmu", "No file", None).is_empty());
        assert!(manifest.find_candidates("lmu", "Monza", None).is_empty());
        assert!(
            manifest
                .find_candidates("iracing", "Interlagos", None)
                .is_empty()
        );
    }

    #[test]
    fn refuses_paths_out_of_the_catalog() {
        assert_eq!(
            safe_relative("layouts/./spa.json"),
            Some(PathBuf::from("layouts").join("spa.json"))
        );
        assert_eq!(safe_relative("../secrets.json"), None);
        assert_eq!(safe_relative("layouts/../../secrets.json"), None);
        assert_eq!(safe_relative("/etc/passwd"), None);
        assert_eq!(safe_relative(""), None);
    }

    async fn build_catalog(
        root: &Path,
        manifest: serde_json::Value,
        layouts: &[(&str, serde_json::Value)],
    ) {
        for (rel, body) in layouts {
            write_whole(&root.join(rel), body.to_string().as_bytes())
                .await
                .unwrap();
        }
        write_whole(&root.join("manifest.json"), manifest.to_string().as_bytes())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn resolves_shared_layout_and_rejects_mismatched_length() {
        let dir = tempfile::tempdir().unwrap();
        build_catalog(
            dir.path(),
            serde_json::json!({
                "version": 1,
                "tracks": {
                    "lmu": [
                        {"trackName": "Watkins Glen International", "layout": "watkins-glen-boot"},
                        {"trackName": "Silverstone Grand Prix Circuit - WEC", "layout": "silverstone-gp"}
                    ],
                    "iracing": [
                        {"trackId": "watkinsglen 2021 fullcourse", "trackName": "Watkins Glen - Boot", "layout": "watkins-glen-boot"}
                    ]
                }
            }),
            &[
                (
                    "layouts/watkins-glen-boot.json",
                    serde_json::json!({
                        "name": "Watkins Glen International (Boot)",
                        "length": 5473,
                        "source": "Bono track catalog (MIT)",
                        "pitentry": 0.938,
                        "turn": [{"number": 1, "name": "The Ninety", "start": 0.024, "marker": 0.029, "end": 0.041}]
                    }),
                ),
                (
                    "layouts/silverstone-gp.json",
                    serde_json::json!({
                        "name": "Silverstone Circuit (GP)",
                        "length": 5891,
                        "source": "Bono track catalog (MIT)",
                        "turn": [{"number": 1, "name": "Abbey", "start": 0.02, "marker": 0.04, "end": 0.06}]
                    }),
                ),
            ],
        )
        .await;

        let mut manifest = Manifest::new(dir.path().to_owned(), None);

        // Shared physical layout works for both LMU (5552 m) and iRacing (5407 m)
        let lmu = TrackData::new("lmu")
            .get(&mut manifest, "Watkins Glen International", Some(5552.0))
            .await
            .unwrap()
            .expect("Watkins Glen LMU");
        assert_eq!(lmu["source_track"], "Watkins Glen International");
        assert_eq!(lmu["length"], 5552.0);
        assert_eq!(lmu["turn"][0]["name"], "The Ninety");

        let ir = TrackData::new("iracing")
            .get(&mut manifest, "watkinsglen 2021 fullcourse", Some(5407.0))
            .await
            .unwrap()
            .expect("Watkins Glen iRacing");
        assert_eq!(ir["source_track"], "watkinsglen 2021 fullcourse");
        assert_eq!(ir["length"], 5407.0);

        // Silverstone National (2638 m) must NOT match Silverstone GP (5891 m)
        assert!(
            TrackData::new("lmu")
                .get(
                    &mut manifest,
                    "Silverstone Grand Prix Circuit - WEC",
                    Some(2638.0)
                )
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn user_override_directory_wins_over_bundled_catalog() {
        let bundled = tempfile::tempdir().unwrap();
        let override_dir = tempfile::tempdir().unwrap();

        build_catalog(
            bundled.path(),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Monza", "layout": "monza-gp"}]}}),
            &[(
                "layouts/monza-gp.json",
                serde_json::json!({"name": "Bundled Monza", "length": 5793, "turn": [{"number": 1, "start": 0.1, "end": 0.2}]}),
            )],
        )
        .await;
        build_catalog(
            override_dir.path(),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Monza", "layout": "monza-custom"}]}}),
            &[(
                "layouts/monza-custom.json",
                serde_json::json!({"name": "Custom Monza", "length": 5793, "turn": [{"number": 1, "start": 0.1, "end": 0.2}]}),
            )],
        )
        .await;

        let mut manifest = Manifest::new(
            bundled.path().to_owned(),
            Some(override_dir.path().to_owned()),
        );
        let track = TrackData::new("lmu")
            .get(&mut manifest, "Monza", Some(5793.0))
            .await
            .unwrap()
            .expect("override");
        assert_eq!(track["name"], "Custom Monza");
    }

    #[tokio::test]
    async fn legacy_track_cache_folder_is_ignored_in_favor_of_bundled_catalog() {
        let assets = tempfile::tempdir().unwrap();
        let pref = tempfile::tempdir().unwrap();

        build_catalog(
            &assets.path().join("tracks"),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Circuit de la Sarthe", "layout": "le-mans-sarthe"}]}}),
            &[(
                "layouts/le-mans-sarthe.json",
                serde_json::json!({"name": "Bundled Le Mans", "length": 13626, "turn": [{"number": 1, "start": 0.05, "end": 0.08}]}),
            )],
        )
        .await;
        // Legacy Lovely cache under `<pref>/track/` must NOT override the bundled catalog.
        build_catalog(
            &pref.path().join("track"),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Circuit de la Sarthe", "path": "lmu/sarthe.json"}]}}),
            &[(
                "lmu/sarthe.json",
                serde_json::json!({"name": "Cached Lovely Le Mans", "length": 13623, "turn": [{"number": 1, "start": 0.05, "end": 0.08}]}),
            )],
        )
        .await;

        let sync = TrackSync::new(assets.path(), pref.path()).await;
        let mut manifest = sync.manifest.lock().await;
        let track = TrackData::new("lmu")
            .get(&mut manifest, "Circuit de la Sarthe", Some(13626.0))
            .await
            .unwrap()
            .expect("bundled layout");
        assert_eq!(track["name"], "Bundled Le Mans");
    }

    #[tokio::test]
    async fn invalid_override_layout_json_falls_back_to_bundled_catalog() {
        let bundled = tempfile::tempdir().unwrap();
        let override_dir = tempfile::tempdir().unwrap();

        build_catalog(
            bundled.path(),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Monza", "layout": "monza-gp"}]}}),
            &[(
                "layouts/monza-gp.json",
                serde_json::json!({"name": "Bundled Monza", "length": 5793, "turn": [{"number": 1, "start": 0.1, "end": 0.2}]}),
            )],
        )
        .await;
        write_whole(
            &override_dir.path().join("manifest.json"),
            br#"{"tracks":{"lmu":[{"trackName":"Monza","layout":"monza-broken"}]}}"#,
        )
        .await
        .unwrap();
        write_whole(
            &override_dir.path().join("layouts/monza-broken.json"),
            b"{ not valid json",
        )
        .await
        .unwrap();

        let mut manifest = Manifest::new(
            bundled.path().to_owned(),
            Some(override_dir.path().to_owned()),
        );
        let track = TrackData::new("lmu")
            .get(&mut manifest, "Monza", Some(5793.0))
            .await
            .unwrap()
            .expect("bundled fallback");
        assert_eq!(track["name"], "Bundled Monza");
    }

    #[tokio::test]
    async fn unreadable_override_manifest_falls_back_to_bundled_catalog() {
        let bundled = tempfile::tempdir().unwrap();
        let override_dir = tempfile::tempdir().unwrap();

        build_catalog(
            bundled.path(),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Monza", "layout": "monza-gp"}]}}),
            &[(
                "layouts/monza-gp.json",
                serde_json::json!({"name": "Bundled Monza", "length": 5793, "turn": [{"number": 1, "start": 0.1, "end": 0.2}]}),
            )],
        )
        .await;
        // Make `<override>/manifest.json` a directory so reading it fails with a non-NotFound I/O error.
        tokio::fs::create_dir_all(override_dir.path().join("manifest.json"))
            .await
            .unwrap();

        let mut manifest = Manifest::new(
            bundled.path().to_owned(),
            Some(override_dir.path().to_owned()),
        );
        let track = TrackData::new("lmu")
            .get(&mut manifest, "Monza", Some(5793.0))
            .await
            .unwrap()
            .expect("bundled fallback on unreadable override manifest");
        assert_eq!(track["name"], "Bundled Monza");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_redoes_lookup_when_track_length_arrives() {
        use crate::sqlite::Database;
        use bono_sim::{
            recorder::{Recorder, open_read_write},
            sys::bono_session_info,
        };

        let catalog = tempfile::tempdir().unwrap();
        build_catalog(
            catalog.path(),
            serde_json::json!({"tracks": {"lmu": [{"trackName": "Silverstone", "layout": "silverstone-gp"}]}}),
            &[(
                "layouts/silverstone-gp.json",
                serde_json::json!({"name": "Silverstone GP", "length": 5891, "turn": [{"number": 1, "start": 0.02, "end": 0.06}]}),
            )],
        )
        .await;

        let game = tempfile::tempdir().unwrap();
        // First session row has track name without a valid lap length.
        let recorder = Recorder::new(game.path()).unwrap();
        let mut s1 = bono_session_info::default();
        s1.track = Some("Silverstone".to_owned()).into();
        s1.track_length = None.into();
        recorder.push_scoring(s1, Vec::new());
        recorder.flush();
        let db_path = recorder.active_path().unwrap();
        drop(recorder);

        let one = std::num::NonZeroUsize::new(1).unwrap();
        let db = Pool::new(
            Database::read_only(Arc::new(db_path.clone())),
            one,
            one,
        );
        let manifest = Arc::new(Mutex::new(Manifest::new(catalog.path().to_owned(), None)));
        let track_data = Arc::new(Mutex::new(TrackData::new("lmu")));

        let first = sync(db.clone(), track_data.clone(), manifest.clone(), None)
            .await
            .unwrap()
            .expect("initial sync without length");
        assert!(first.found);
        assert_eq!(first.synced.2, None);
        assert!(game.path().join(TRACK_FILE).exists());

        // Later session row reports the National length (2638 m), incompatible with GP (5891 m).
        let writer = open_read_write(&db_path).unwrap();
        writer
            .execute(
                "INSERT INTO session (track, track_length) VALUES (?1, ?2)",
                ("Silverstone", 2638.0_f64),
            )
            .unwrap();
        drop(writer);

        let second = sync(db, track_data, manifest, Some(first.synced))
            .await
            .unwrap()
            .expect("must re-sync once track_length is known");
        assert!(!second.found);
        assert_eq!(second.synced.2, Some(2638));
        assert!(
            !game.path().join(TRACK_FILE).exists(),
            "mismatched track.json must be removed once length is known"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_reports_found_false_when_track_is_missing_and_removes_stale_file() {
        use crate::sqlite::Database;
        use bono_sim::{
            recorder::Recorder,
            sys::bono_session_info,
        };

        let catalog = tempfile::tempdir().unwrap();
        build_catalog(
            catalog.path(),
            serde_json::json!({"tracks": {"lmu": []}}),
            &[],
        )
        .await;

        let game = tempfile::tempdir().unwrap();
        // Leave a stale track.json next to the database
        write_whole(&game.path().join(TRACK_FILE), br#"{"name":"Old"}"#)
            .await
            .unwrap();

        let recorder = Recorder::new(game.path()).unwrap();
        let mut session = bono_session_info::default();
        session.track = Some("Unknown Circuit".to_owned()).into();
        recorder.push_scoring(session, Vec::new());
        recorder.flush();
        let db_path = recorder.active_path().unwrap();
        drop(recorder);

        let one = std::num::NonZeroUsize::new(1).unwrap();
        let db = Pool::new(Database::read_only(Arc::new(db_path)), one, one);
        let manifest = Arc::new(Mutex::new(Manifest::new(catalog.path().to_owned(), None)));
        let track_data = Arc::new(Mutex::new(TrackData::new("lmu")));

        let res = sync(db.clone(), track_data.clone(), manifest.clone(), None)
            .await
            .unwrap()
            .expect("synced");
        assert!(!res.found, "missing track must report found=false");
        assert_eq!(res.synced.1, "Unknown Circuit");
        assert!(
            !game.path().join(TRACK_FILE).exists(),
            "stale track.json removed"
        );

        // Second poll with same key is a no-op
        assert!(
            sync(db, track_data, manifest, Some(res.synced))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn bundled_catalog_loads_and_validates_all_layouts() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/tracks");
        let manifest_path = dir.join("manifest.json");
        let bytes = tokio::fs::read(&manifest_path)
            .await
            .expect("bundled assets/tracks/manifest.json must exist");
        let raw: serde_json::Value = serde_json::from_slice(&bytes).expect("valid manifest JSON");
        let tracks = raw["tracks"].as_object().expect("tracks map");

        for sim in ["lmu", "iracing", "rrre"] {
            let entries = tracks
                .get(sim)
                .and_then(serde_json::Value::as_array)
                .unwrap_or_else(|| panic!("missing simulator {sim} in bundled manifest"));
            assert!(!entries.is_empty(), "simulator {sim} has no tracks");
            for entry in entries {
                let layout = entry["layout"]
                    .as_str()
                    .expect("each manifest entry must specify layout");
                if let Some(path) = entry.get("path").and_then(serde_json::Value::as_str) {
                    assert_eq!(
                        path,
                        format!("layouts/{layout}.json"),
                        "mismatched path vs layout in {sim} manifest entry: {entry}"
                    );
                }
                let rel = safe_relative(&format!("layouts/{layout}.json"))
                    .expect("valid relative layout path");
                let lbytes = tokio::fs::read(dir.join(&rel))
                    .await
                    .unwrap_or_else(|e| panic!("missing layout {}: {e}", rel.display()));
                let ljson: serde_json::Value = serde_json::from_slice(&lbytes)
                    .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", rel.display()));
                let source = ljson["source"]
                    .as_str()
                    .unwrap_or_else(|| panic!("missing source in {}", rel.display()));
                assert!(
                    !source.to_lowercase().contains("lovely-track-data")
                        && !source.to_lowercase().contains("by-nc"),
                    "forbidden non-commercial source in {}: {source}",
                    rel.display()
                );
                let turns = ljson["turn"]
                    .as_array()
                    .unwrap_or_else(|| panic!("missing turn array in {}", rel.display()));
                assert!(!turns.is_empty(), "empty turn array in {}", rel.display());

                // Turn numbers must strictly increase along the lap (allowing at most one wrap across start/finish).
                let nums: Vec<(i64, String)> = turns
                    .iter()
                    .filter_map(|t| {
                        let n = t.get("number")?;
                        if let Some(i) = n.as_i64() {
                            Some((i, String::new()))
                        } else if let Some(s) = n.as_str() {
                            let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
                            let head: i64 = s[..split].parse().ok()?;
                            Some((head, s[split..].to_owned()))
                        } else {
                            None
                        }
                    })
                    .collect();
                let drops: Vec<usize> = nums
                    .windows(2)
                    .enumerate()
                    .filter_map(|(i, w)| (w[0] >= w[1]).then_some(i))
                    .collect();
                let monotonic = match drops.as_slice() {
                    [] => true,
                    &[idx] => {
                        let rotated = nums[idx + 1..].iter().chain(&nums[..=idx]);
                        rotated.clone().zip(rotated.skip(1)).all(|(a, b)| a < b)
                    }
                    _ => false,
                };
                assert!(
                    monotonic,
                    "non-monotonic turn numbers in {}: {:?}",
                    rel.display(),
                    nums
                );
            }
        }

        // Spot-check Watkins Glen LMU resolution (regression test for the 2026-12-17 incident)
        let mut manifest = Manifest::new(dir, None);
        let wg = TrackData::new("lmu")
            .get(&mut manifest, "Watkins Glen International", Some(5552.0))
            .await
            .unwrap()
            .expect("Watkins Glen LMU must resolve from bundled catalog");
        let turns = wg["turn"].as_array().unwrap();
        assert!(
            turns.iter().any(|t| {
                t.get("number").and_then(serde_json::Value::as_i64) == Some(8)
                    && t.get("name")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|n| n.to_lowercase().contains("heel"))
            }),
            "Watkins Glen Turn 8 must be The Heel: {turns:?}"
        );

        // Spot-check Imola Rivazza 1 (T17, left) and Rivazza 2 (T18, left)
        let imola = TrackData::new("lmu")
            .get(
                &mut manifest,
                "Autodromo Internazionale Enzo e Dino Ferrari",
                Some(4909.0),
            )
            .await
            .unwrap()
            .expect("Imola LMU must resolve from bundled catalog");
        let imola_turns = imola["turn"].as_array().unwrap();
        let t16 = imola_turns
            .iter()
            .find(|t| t.get("number").and_then(serde_json::Value::as_i64) == Some(16))
            .unwrap();
        let t17 = imola_turns
            .iter()
            .find(|t| t.get("number").and_then(serde_json::Value::as_i64) == Some(17))
            .unwrap();
        let t18 = imola_turns
            .iter()
            .find(|t| t.get("number").and_then(serde_json::Value::as_i64) == Some(18))
            .unwrap();
        assert!(
            t16.get("name").is_none(),
            "Imola T16 right kink must not be named Rivazza: {t16}"
        );
        assert_eq!(t17["name"], "Rivazza 1");
        assert_eq!(t17["direction"], 0);
        assert_eq!(t18["name"], "Rivazza 2");
        assert_eq!(t18["direction"], 0);
    }
}
