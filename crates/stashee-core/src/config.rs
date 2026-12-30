//! User preferences (`config.toml`). Hand-editable; every field has a
//! default, so a partial or missing file always works. The first run
//! materializes [`Config::TEMPLATE`] — a fully commented copy of the
//! defaults — so the file documents itself.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::tmux;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub appearance: Appearance,
    pub behavior: Behavior,
    pub keys: Keys,
    pub voice: Voice,
    /// Workflow templates, keyed by workflow name. Applied once, when
    /// a workflow with a matching name (by tmux slug, so "My Proj" and
    /// "my-proj" collide here exactly as everywhere else) is created.
    pub workflows: BTreeMap<String, WorkflowTemplate>,
}

/// Declared panes for a workflow created by name — the config is the
/// declaration, `state.toml` stays the runtime truth. An existing
/// workflow is never reshaped by its template.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowTemplate {
    pub panes: Vec<PaneTemplate>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneTemplate {
    /// SSH destination (anything `ssh` accepts); absent = local pane.
    pub ssh: Option<String>,
    /// Working directory. Local panes expand a leading `~` against the
    /// local home; for SSH panes the path is resolved on the remote.
    pub cwd: Option<String>,
    /// Command executed when the pane's tmux *session* is created —
    /// never on reattach — with the shell kept after it exits.
    pub run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// Terminal surface opacity, clamped to `0.0..=1.0` on load.
    pub opacity: f64,
    /// Pango font description; empty means the system monospace font.
    pub font: String,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            opacity: 0.88,
            font: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Behavior {
    pub confirm_workflow_delete: bool,
    /// Desktop notifications & sidebar badges for explicit notifications
    /// (`stashee notify`, OSC 9/99/777) and interactive prompts in
    /// unfocused panes.
    pub notifications: bool,
    /// Also notify on standalone terminal bells (`BEL`) from unfocused panes.
    pub bell_notifications: bool,
    /// Heuristic: also notify when sustained output settles into silence.
    /// Off by default because dev servers and background logs trigger it;
    /// prefer `stashee notify` in agent hooks instead.
    pub idle_notifications: bool,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            confirm_workflow_delete: true,
            notifications: true,
            bell_notifications: true,
            idle_notifications: false,
        }
    }
}

/// Voice input (roadmap v2, shipping in pieces) — strictly opt-in,
/// off by default, per SPEC.md "Voice input".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Voice {
    pub enabled: bool,
    /// Recognition language: `"auto"` detects spoken language among the
    /// model's languages (en, ru, uk) via `tinylid`; or pin a specific
    /// code (`"en"`, `"ru"`, `"uk"`).
    pub language: String,
    /// Minutes without dictation before the loaded speech model is
    /// dropped to give its RAM back; `0` keeps it loaded for the
    /// app's life. The default is long enough that a work session
    /// with long pauses between dictations never waits on a reload.
    pub unload_after_minutes: u64,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            enabled: false,
            language: "auto".to_owned(),
            unload_after_minutes: 60,
        }
    }
}

/// Keybindings in GTK accelerator syntax (`"<Ctrl><Shift>t"`,
/// `"<Alt>Left"`). An empty string disables the binding. Validation
/// happens in the frontend — this crate never depends on GTK.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Keys {
    pub new_pane: String,
    pub new_ssh_pane: String,
    pub close_pane: String,
    pub zoom_pane: String,
    pub search: String,
    pub focus_left: String,
    pub focus_right: String,
    pub focus_up: String,
    pub focus_down: String,
    pub copy: String,
    pub paste: String,
    pub voice: String,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            new_pane: "<Ctrl>t".to_owned(),
            new_ssh_pane: "<Ctrl><Shift>t".to_owned(),
            close_pane: "<Ctrl><Shift>w".to_owned(),
            zoom_pane: "<Ctrl><Shift>z".to_owned(),
            search: "<Ctrl><Shift>f".to_owned(),
            focus_left: "<Alt>Left".to_owned(),
            focus_right: "<Alt>Right".to_owned(),
            focus_up: "<Alt>Up".to_owned(),
            focus_down: "<Alt>Down".to_owned(),
            copy: "<Ctrl><Shift>c".to_owned(),
            paste: "<Ctrl><Shift>v".to_owned(),
            voice: "<Ctrl><Shift>space".to_owned(),
        }
    }
}

impl Config {
    /// The self-documenting config written on first run: prose lines
    /// start with `## `, every default with `# ` — uncomment to
    /// override. `template_stays_true_to_defaults` keeps it honest.
    pub const TEMPLATE: &str = "\
## stashee configuration.
## Everything here is optional: the values below are the defaults,
## commented out — uncomment a line to override it. The running app
## picks up saved changes instantly. `stashee config` opens this file.
##
## This copy is yours — updates never rewrite it. Options added by
## newer versions appear in config.toml.default next to this file,
## which is regenerated on every launch.

[appearance]
## Window backdrop opacity, 0.0 to 1.0.
# opacity = 0.88

## Terminal font, a Pango description like \"JetBrains Mono 12\".
## Empty picks the system monospace font.
# font = \"\"

[behavior]
## Ask for confirmation before deleting a workflow.
# confirm_workflow_delete = true

## Desktop notifications and sidebar badges when an unfocused pane
## emits a notification (`stashee notify`, OSC 9 / 99 / 777) or waits
## on an interactive prompt.
# notifications = true

## Also treat a standalone terminal bell (BEL) in an unfocused pane as
## a notification. Ignored when notifications = false.
# bell_notifications = true

## Heuristic: notify when sustained pane output settles into silence.
## Off by default to avoid noise from dev servers and log streams;
## prefer calling `stashee notify` from agent hooks.
# idle_notifications = false

[keys]
## GTK accelerator syntax: modifiers in angle brackets, then the key —
## \"<Ctrl><Shift>t\", \"<Alt>Left\", \"F11\". Set a binding to \"\" to
## disable it. Alt+1..9 (switch to the n-th workflow) is fixed.
# new_pane = \"<Ctrl>t\"
# new_ssh_pane = \"<Ctrl><Shift>t\"
# close_pane = \"<Ctrl><Shift>w\"
# zoom_pane = \"<Ctrl><Shift>z\"
# search = \"<Ctrl><Shift>f\"
# focus_left = \"<Alt>Left\"
# focus_right = \"<Alt>Right\"
# focus_up = \"<Alt>Up\"
# focus_down = \"<Alt>Down\"
# copy = \"<Ctrl><Shift>c\"
# paste = \"<Ctrl><Shift>v\"
## Voice input toggle — does nothing unless [voice] enabled below.
# voice = \"<Ctrl><Shift>space\"

[voice]
## Voice input, an experimental preview of the v2 feature: the voice
## key starts recording into the focused pane, pressing it again
## stops, Esc cancels. Capture runs through PipeWire (`pw-record`);
## recognition is local (TinyASR — first use offers the one-time
## ~39 MB model download).
# enabled = false

## Recognition language: \"auto\" detects the spoken language among
## the model's languages (en, ru, uk) per utterance, or set a fixed
## code (\"en\", \"ru\", \"uk\").
# language = \"auto\"

## Minutes without dictation before the speech model is dropped to
## give its ~120 MB of RAM back. Reloading takes a moment and
## overlaps with the next recording. 0 keeps the model in memory for
## the app's life.
# unload_after_minutes = 60

## Workflow templates: declare the panes a workflow starts with. When
## a workflow with a matching name is created — `stashee myproj` or the
## New Workflow dialog — its panes come from here instead of a single
## default shell. `run` executes when a pane's tmux session is
## *created* (never on reattach — reopening the app returns to the
## running program), and the pane falls back to a shell when it exits.
## Omit `ssh` for a local pane; `cwd` is resolved on the remote for SSH
## panes (remote tmux >= 1.9 needed for `cwd` over SSH).
##
##   [[workflows.myproj.panes]]
##   ssh = \"dev\"                  # a Host alias from ~/.ssh/config
##   cwd = \"/opt/myproj\"
##   run = \"claude\"
##
##   [[workflows.myproj.panes]]    # second pane: plain remote shell
##   ssh = \"dev\"
##   cwd = \"/opt/myproj\"
";

    /// The template for `name`, if one is declared. Names collide by
    /// tmux slug — the app-wide uniqueness rule.
    #[must_use]
    pub fn template_for(&self, name: &str) -> Option<&WorkflowTemplate> {
        let slug = tmux::sanitize(name);
        self.workflows
            .iter()
            .find(|(declared, _)| tmux::sanitize(declared) == slug)
            .map(|(_, template)| template)
    }

    /// Missing file → defaults. An unparsable file is an error — never
    /// silently ignore a config the user edited by hand.
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self = if path.exists() {
            let text =
                fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?
        } else {
            Self::default()
        };
        config.appearance.opacity = config.appearance.opacity.clamp(0.0, 1.0);
        Ok(config)
    }

    /// Write [`TEMPLATE`](Self::TEMPLATE) if no config exists yet. An
    /// existing file — whatever its content — is never touched.
    pub fn ensure(path: &Path) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(path, Self::TEMPLATE).with_context(|| format!("writing {}", path.display()))
    }

    /// Keep `config.toml.default` — the full commented template of
    /// *this* build — current next to the user's config. The user's
    /// own file is never rewritten (see [`ensure`]), so this reference
    /// is how options added by newer versions become discoverable.
    pub fn ensure_reference(path: &Path) -> Result<()> {
        if fs::read_to_string(path).is_ok_and(|current| current == Self::TEMPLATE) {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(path, Self::TEMPLATE).with_context(|| format!("writing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let config = Config::load(Path::new("/nonexistent/config.toml")).unwrap();
        assert_eq!(config, Config::default());
        assert!((config.appearance.opacity - 0.88).abs() < 1e-9);
        assert!(config.behavior.confirm_workflow_delete);
    }

    #[test]
    fn partial_file_fills_the_rest_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[appearance]\nopacity = 0.5\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert!((config.appearance.opacity - 0.5).abs() < 1e-9);
        assert_eq!(config.appearance.font, "");
        assert!(config.behavior.confirm_workflow_delete);
        assert_eq!(config.keys, Keys::default());
    }

    #[test]
    fn out_of_range_opacity_is_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[appearance]\nopacity = 7.0\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert!((config.appearance.opacity - 1.0).abs() < 1e-9);
    }

    #[test]
    fn garbage_errors_instead_of_guessing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "appearance = \"yes\"").unwrap();
        assert!(Config::load(&path).is_err());
    }

    #[test]
    fn keys_load_and_may_be_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[keys]\nnew_pane = \"<Ctrl>n\"\nclose_pane = \"\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.keys.new_pane, "<Ctrl>n");
        assert_eq!(config.keys.close_pane, "");
        assert_eq!(config.keys.copy, "<Ctrl><Shift>c");
    }

    /// `docs/config.toml.example` is the browsable copy of the
    /// first-run template — for people reading the repo, not their
    /// disk. This keeps it byte-identical to the code; refresh it
    /// with `STASHEE_REGEN=1 cargo test -p stashee-core`.
    #[test]
    fn example_file_in_docs_matches_template() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/config.toml.example"
        );
        if std::env::var_os("STASHEE_REGEN").is_some() {
            fs::write(path, Config::TEMPLATE).unwrap();
        }
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            Config::TEMPLATE,
            "docs/config.toml.example is stale — refresh with STASHEE_REGEN=1 cargo test -p stashee-core"
        );
    }

    #[test]
    fn voice_options_load_over_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[voice]\nenabled = true\nlanguage = \"ru\"\nunload_after_minutes = 0\n",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.voice.enabled);
        assert_eq!(config.voice.language, "ru");
        assert_eq!(config.voice.unload_after_minutes, 0);
        assert_eq!(Voice::default().language, "auto");
        assert_eq!(Voice::default().unload_after_minutes, 60);
    }

    #[test]
    fn template_parses_to_defaults_as_written() {
        let config: Config = toml::from_str(Config::TEMPLATE).unwrap();
        assert_eq!(config, Config::default());
    }

    /// Uncommenting every default in the template must reproduce
    /// `Config::default()` exactly — the file's documentation can
    /// never drift from the code.
    #[test]
    fn template_stays_true_to_defaults() {
        let uncommented: String = Config::TEMPLATE
            .lines()
            .filter(|line| !line.starts_with("##"))
            .map(|line| line.strip_prefix("# ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let config: Config = toml::from_str(&uncommented).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn workflow_templates_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
[[workflows.myproj.panes]]
ssh = "dev"
cwd = "/opt/myproj"
run = "claude"

[[workflows.myproj.panes]]
cwd = "~/notes"
"#,
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        let template = config.template_for("myproj").unwrap();
        assert_eq!(template.panes.len(), 2);
        assert_eq!(template.panes[0].ssh.as_deref(), Some("dev"));
        assert_eq!(template.panes[0].cwd.as_deref(), Some("/opt/myproj"));
        assert_eq!(template.panes[0].run.as_deref(), Some("claude"));
        assert_eq!(template.panes[1].ssh, None);
        assert_eq!(template.panes[1].run, None);
    }

    #[test]
    fn templates_match_by_slug_like_workflow_names_do() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[[workflows.\"My Proj\".panes]]\nrun = \"claude\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.template_for("my-proj").is_some());
        assert!(config.template_for("MY PROJ").is_some());
        assert!(config.template_for("other").is_none());
    }

    #[test]
    fn reference_is_created_and_kept_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml.default");
        Config::ensure_reference(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), Config::TEMPLATE);
        // A stale copy from an older version is replaced...
        fs::write(&path, "## old template\n").unwrap();
        Config::ensure_reference(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), Config::TEMPLATE);
        // ...and a current one is left alone (no pointless rewrite).
        Config::ensure_reference(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), Config::TEMPLATE);
    }

    #[test]
    fn ensure_writes_once_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        Config::ensure(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), Config::TEMPLATE);
        fs::write(&path, "[appearance]\nopacity = 0.3\n").unwrap();
        Config::ensure(&path).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[appearance]\nopacity = 0.3\n"
        );
    }
}
