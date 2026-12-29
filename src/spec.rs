//! The graph as JSON: what a file (`--graph`) and `/graph/set` hold.
//!
//! It is declarative. Setting a graph again keeps every plugin that is still
//! in it running, and changes only what differs.
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

fn one() -> f64 {
    1.0
}
fn yes() -> bool {
    true
}
fn default_tempo() -> f64 {
    120.0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphSpec {
    #[serde(default = "default_tempo")]
    pub tempo: f64,
    #[serde(default)]
    pub tracks: Vec<TrackSpec>,
    #[serde(default)]
    pub master: MasterSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MasterSpec {
    /// Before the effects.
    #[serde(default = "one")]
    pub gain: f64,
    #[serde(default)]
    pub fx: Vec<FxSpec>,
}
impl Default for MasterSpec {
    fn default() -> Self {
        Self { gain: 1.0, fx: Vec::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackSpec {
    pub id: String,
    pub instrument: NodeSpec,
    #[serde(default)]
    pub fx: Vec<FxSpec>,
    /// After the effects. 0 mutes.
    #[serde(default = "one")]
    pub gain: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FxSpec {
    pub id: String,
    #[serde(flatten)]
    pub node: NodeSpec,
    #[serde(default)]
    pub bypass: bool,
    /// The track whose sound before its effects drives the sidechain; none = the effect's own input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidechain: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSpec {
    /// A name in the library, or the path of a .clap.
    pub plugin: String,
    /// Which plugin of a .clap that has several.
    #[serde(default, rename = "pluginId", skip_serializing_if = "Option::is_none")]
    pub plugin_id: Option<String>,
    /// Values by parameter id (or name, where the library has names). The rest is as the plugin (or `state`) has it.
    #[serde(default)]
    pub params: BTreeMap<String, f64>,
    /// The plugin's own state, e.g. a Six Sines .sxsnp. Changing it reloads the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StateSpec>,
    /// Structured state of an avTools effect, base64. Changes while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// Build options of an avTools plugin ("voices", "seed"). Changing one reloads the plugin.
    #[serde(default)]
    pub options: BTreeMap<String, f64>,
    /// Whether it is told the tempo.
    #[serde(default = "yes")]
    pub transport: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StateSpec {
    Text(String),
    Base64 { base64: String },
    /// Files are read where the graph is: only in a graph from a file.
    File { file: PathBuf },
}

pub fn decode64(text: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(text).context("bad base64")
}

impl NodeSpec {
    /// Whether a plugin made from `self` can become `next` without being reloaded.
    pub fn same_plugin(&self, next: &NodeSpec) -> bool {
        self.plugin == next.plugin
            && self.plugin_id == next.plugin_id
            && self.state == next.state
            && self.options == next.options
            && self.transport == next.transport
            && (self.data.is_none() || next.data.is_some())
    }

    pub fn state_bytes(&self) -> Result<Option<Vec<u8>>> {
        Ok(match &self.state {
            None => None,
            Some(StateSpec::Text(text)) => Some(text.as_bytes().to_vec()),
            Some(StateSpec::Base64 { base64 }) => Some(decode64(base64)?),
            Some(StateSpec::File { file }) => Some(std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?),
        })
    }
}

impl GraphSpec {
    pub fn from_json(text: &str) -> Result<Self> {
        let spec: Self = serde_json::from_str(text).context("bad graph")?;
        spec.check()?;
        Ok(spec)
    }

    /// Paths in the file are relative to it.
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut spec = Self::from_json(&text).with_context(|| path.display().to_string())?;
        let dir = path.parent().unwrap_or(Path::new("."));
        for node in spec.nodes_mut() {
            if node.plugin.ends_with(".clap") {
                node.plugin = dir.join(&node.plugin).to_string_lossy().into_owned();
            }
            if let Some(StateSpec::File { file }) = &mut node.state {
                *file = dir.join(&*file);
            }
        }
        Ok(spec)
    }

    fn nodes_mut(&mut self) -> impl Iterator<Item = &mut NodeSpec> {
        self.tracks
            .iter_mut()
            .flat_map(|t| std::iter::once(&mut t.instrument).chain(t.fx.iter_mut().map(|f| &mut f.node)))
            .chain(self.master.fx.iter_mut().map(|f| &mut f.node))
    }

    /// A network client may use only what is in the library: a path would load any code.
    pub fn only_library(&mut self, library: &Library) -> Result<()> {
        for node in self.nodes_mut() {
            if !library.plugins.contains_key(&node.plugin) {
                bail!("there is no \"{}\" in the library", node.plugin);
            }
            if matches!(node.state, Some(StateSpec::File { .. })) {
                bail!("a state file can only be named in a graph file");
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        let id_ok = |id: &str| !id.is_empty() && !id.contains(['/', ' ', '#', '*', ',', '?', '[', ']', '{', '}']);
        if !(self.tempo.is_finite() && self.tempo > 0.0) {
            bail!("bad tempo");
        }
        let mut tracks = HashSet::new();
        for track in &self.tracks {
            if !id_ok(&track.id) || !tracks.insert(track.id.as_str()) {
                bail!("bad or repeated track id \"{}\"", track.id);
            }
        }
        let chains = self.tracks.iter().map(|t| (&t.fx, t.gain)).chain([(&self.master.fx, self.master.gain)]);
        for (fx, gain) in chains {
            if !gain.is_finite() {
                bail!("bad gain");
            }
            let mut ids = HashSet::new();
            for effect in fx {
                if !id_ok(&effect.id) || !ids.insert(effect.id.as_str()) {
                    bail!("bad or repeated effect id \"{}\"", effect.id);
                }
            }
        }
        Ok(())
    }
}

/// Plugins by short name (plugins/out/library.json).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Library {
    pub plugins: HashMap<String, LibraryEntry>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct LibraryEntry {
    pub path: PathBuf,
    #[serde(default)]
    pub id: Option<String>,
    /// Parameter ids by name.
    #[serde(default)]
    pub params: HashMap<String, u32>,
}
impl Library {
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        let mut library: Self = serde_json::from_str(&text).with_context(|| path.display().to_string())?;
        let dir = path.parent().unwrap_or(Path::new("."));
        for entry in library.plugins.values_mut() {
            entry.path = dir.join(&entry.path);
        }
        Ok(library)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_round_trip() {
        let spec = GraphSpec::from_json(r#"{"tracks":[{"id":"a","instrument":{"plugin":"plaits","params":{"0":3}},"fx":[{"id":"d","plugin":"fx/dub-delay","sidechain":"a"}]}]}"#).unwrap();
        assert_eq!((spec.tempo, spec.tracks[0].gain, spec.master.gain), (120.0, 1.0, 1.0));
        assert!(spec.tracks[0].fx[0].node.transport && !spec.tracks[0].fx[0].bypass);
        let again = GraphSpec::from_json(&serde_json::to_string(&spec).unwrap()).unwrap();
        assert_eq!(spec.tracks[0].fx[0].node, again.tracks[0].fx[0].node);
    }

    #[test]
    fn refuses_bad_ids() {
        for tracks in [r#"{"id":"a/b","instrument":{"plugin":"x"}}"#, r#"{"id":"a","instrument":{"plugin":"x"}},{"id":"a","instrument":{"plugin":"x"}}"#] {
            assert!(GraphSpec::from_json(&format!(r#"{{"tracks":[{tracks}]}}"#)).is_err());
        }
    }

    #[test]
    fn network_graphs_cannot_name_paths() {
        let mut spec = GraphSpec::from_json(r#"{"tracks":[{"id":"a","instrument":{"plugin":"/tmp/evil.clap"}}]}"#).unwrap();
        assert!(spec.only_library(&Library::default()).is_err());
    }

    #[test]
    fn what_reloads() {
        let node = |json: &str| serde_json::from_str::<NodeSpec>(json).unwrap();
        let a = node(r#"{"plugin":"p","params":{"1":1}}"#);
        assert!(a.same_plugin(&node(r#"{"plugin":"p","params":{"1":2}}"#)));
        assert!(!a.same_plugin(&node(r#"{"plugin":"p","state":"x"}"#)));
        assert!(!a.same_plugin(&node(r#"{"plugin":"p","options":{"voices":2}}"#)));
    }
}
