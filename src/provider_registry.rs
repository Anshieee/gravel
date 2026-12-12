//! The Agent Client Protocol registry that T3 Code reads by default.
//!
//! T3 fetches `<cache>/acp-registry/registry.json` plus the per-agent icon
//! files and uses the bundled copies when it cannot reach the network. We do
//! the same, at the same cache path, so a provider mark or an agent listing
//! comes from the same source. Nothing here is authored by us: the registry
//! and the icons are the registry's own files, cached the way T3 caches them.

use std::path::{Path, PathBuf};

pub const REGISTRY_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// Agents whose mark this build can draw: the painter has no SVG renderer, so
/// a fetched SVG icon is cached but the mark is drawn from a bundled raster.
pub const BUNDLED_MARKS: &[(&str, &[u8])] =
    &[("codex-acp", include_bytes!("../assets/provider/codex-white.png"))];

/// Rasterise an SVG icon into an egui image. The registry serves
/// `fill="currentColor"`, which usvg resolves to black, so it is resolved to
/// white first and the painter tints it with the palette colour.
pub fn rasterize(svg: &str, size: u32) -> Option<egui::ColorImage> {
    let white = svg.replace("currentColor", "#ffffff");
    let tree = resvg::usvg::Tree::from_str(&white, &resvg::usvg::Options::default()).ok()?;
    let longest = tree.size().width().max(tree.size().height());
    if longest <= 0.0 {
        return None;
    }
    let scale = size as f32 / longest;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(egui::ColorImage::from_rgba_premultiplied(
        [size as usize, size as usize],
        pixmap.data(),
    ))
}

pub fn cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("acp-registry")
}

pub fn registry_path(data_dir: &Path) -> PathBuf {
    cache_dir(data_dir).join("registry.json")
}

pub fn icon_path(data_dir: &Path, agent_id: &str) -> PathBuf {
    cache_dir(data_dir).join(format!("{agent_id}.svg"))
}

/// The cached registry, if a previous refresh wrote one.
pub fn cached_registry(data_dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(registry_path(data_dir)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The registry's icon URL for one agent id.
pub fn icon_url(registry: &serde_json::Value, agent_id: &str) -> Option<String> {
    registry
        .get("agents")?
        .as_array()?
        .iter()
        .find(|agent| agent.get("id").and_then(|id| id.as_str()) == Some(agent_id))?
        .get("icon")?
        .as_str()
        .map(str::to_owned)
}

/// Agent ids the registry lists, in registry order.
pub fn agent_ids(registry: &serde_json::Value) -> Vec<String> {
    registry
        .get("agents")
        .and_then(|agents| agents.as_array())
        .map(|agents| {
            agents
                .iter()
                .filter_map(|agent| agent.get("id").and_then(|id| id.as_str()).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Refresh the cache on a background thread. Every failure is silent: the
/// previous cache and the bundled copies stay in use, so an offline machine
/// behaves exactly as it does today.
pub fn spawn_refresh(data_dir: PathBuf, ctx: egui::Context) {
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        runtime.block_on(async move {
            let Ok(client) = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(12))
                .build()
            else {
                return;
            };
            let Ok(response) = client.get(REGISTRY_URL).send().await else {
                return;
            };
            if !response.status().is_success() {
                return;
            }
            let Ok(text) = response.text().await else {
                return;
            };
            let Ok(registry) = serde_json::from_str::<serde_json::Value>(&text) else {
                return;
            };
            if std::fs::create_dir_all(cache_dir(&data_dir)).is_err() {
                return;
            }
            if std::fs::write(registry_path(&data_dir), &text).is_err() {
                return;
            }
            for (agent_id, _) in BUNDLED_MARKS {
                let Some(url) = icon_url(&registry, agent_id) else {
                    continue;
                };
                let Ok(icon) = client.get(&url).send().await else {
                    continue;
                };
                let Ok(bytes) = icon.bytes().await else {
                    continue;
                };
                let _ = std::fs::write(icon_path(&data_dir, agent_id), &bytes);
            }
            ctx.request_repaint();
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_url_reads_the_registry_entry() {
        let registry = serde_json::json!({
            "agents": [
                {"id": "other", "icon": "https://example.test/other.svg"},
                {"id": "codex-acp", "icon": "https://example.test/codex-acp.svg"}
            ]
        });
        assert_eq!(
            icon_url(&registry, "codex-acp").as_deref(),
            Some("https://example.test/codex-acp.svg")
        );
        assert_eq!(icon_url(&registry, "missing"), None);
        assert_eq!(agent_ids(&registry), vec!["other".to_owned(), "codex-acp".to_owned()]);
    }

    #[test]
    fn cache_paths_mirror_t3() {
        let dir = Path::new("/tmp/data");
        assert_eq!(registry_path(dir), Path::new("/tmp/data/acp-registry/registry.json"));
        assert_eq!(icon_path(dir, "codex-acp"), Path::new("/tmp/data/acp-registry/codex-acp.svg"));
    }
}
