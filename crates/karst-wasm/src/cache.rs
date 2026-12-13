//! Content-addressed `.karst-cache/wasm/<sha256>.wasm` plugin cache with integrity verification.

use std::fs;
use std::path::{Path, PathBuf};

use karst_core::sha256_hex;

use crate::abi::WasmPlugin;
use crate::error::WasmError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmPluginCache {
    dir: PathBuf,
}

impl WasmPluginCache {
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[must_use]
    pub fn for_project_root(root: &Path) -> Self {
        Self::new(root.join(".karst-cache").join("wasm"))
    }

    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.dir
    }

    /// Load `source_path` and cache its verified WASM binary under `<dir>/<sha256>.wasm`.
    /// Returns `(plugin, cached_path, cache_hit)`.
    pub fn load_or_cache_file(
        &self,
        source_path: &Path,
    ) -> Result<(WasmPlugin, PathBuf, bool), WasmError> {
        let bytes = fs::read(source_path).map_err(|e| {
            WasmError::InvalidBinary(format!("failed to read `{}`: {e}", source_path.display()))
        })?;
        let sha = sha256_hex(&bytes);
        let cached_path = self.dir.join(format!("{sha}.wasm"));

        if cached_path.exists() {
            let cached_bytes = fs::read(&cached_path).map_err(|e| {
                WasmError::InvalidBinary(format!(
                    "failed to read cached plugin `{}`: {e}",
                    cached_path.display()
                ))
            })?;
            let actual_sha = sha256_hex(&cached_bytes);
            if actual_sha != sha {
                return Err(WasmError::InvalidBinary(format!(
                    "cached WASM plugin hash mismatch for `{}` (expected {sha}, found {actual_sha})",
                    cached_path.display()
                )));
            }
            let plugin = WasmPlugin::from_bytes(cached_bytes)?;
            return Ok((plugin, cached_path, true));
        }

        let plugin = WasmPlugin::from_bytes(bytes.clone())?;
        fs::create_dir_all(&self.dir).map_err(|e| {
            WasmError::InvalidBinary(format!(
                "failed to create WASM cache directory `{}`: {e}",
                self.dir.display()
            ))
        })?;

        let tmp_path = self.dir.join(format!(".{sha}.{}.tmp", std::process::id()));
        fs::write(&tmp_path, &bytes).map_err(|e| {
            WasmError::InvalidBinary(format!(
                "failed to write WASM cache temp file `{}`: {e}",
                tmp_path.display()
            ))
        })?;
        fs::rename(&tmp_path, &cached_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            WasmError::InvalidBinary(format!(
                "failed to finalize WASM cache entry `{}`: {e}",
                cached_path.display()
            ))
        })?;

        Ok((plugin, cached_path, false))
    }

    pub fn load_by_sha256(&self, sha256: &str) -> Result<Option<WasmPlugin>, WasmError> {
        if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(WasmError::InvalidBinary(format!(
                "invalid cached WASM sha256 digest `{sha256}`"
            )));
        }
        let norm = sha256.to_ascii_lowercase();
        let cached_path = self.dir.join(format!("{norm}.wasm"));
        if !cached_path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&cached_path).map_err(|e| {
            WasmError::InvalidBinary(format!(
                "failed to read cached plugin `{}`: {e}",
                cached_path.display()
            ))
        })?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != norm {
            return Err(WasmError::InvalidBinary(format!(
                "cached WASM plugin hash mismatch for `{}` (expected {norm}, found {actual_sha})",
                cached_path.display()
            )));
        }
        WasmPlugin::from_bytes(bytes).map(Some)
    }

    pub fn list_cached_hashes(&self) -> Result<Vec<String>, WasmError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let entries = fs::read_dir(&self.dir).map_err(|e| {
            WasmError::InvalidBinary(format!(
                "failed to read WASM cache directory `{}`: {e}",
                self.dir.display()
            ))
        })?;
        let mut hashes = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "wasm") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    hashes.push(stem.to_string());
                }
            }
        }
        hashes.sort();
        Ok(hashes)
    }
}
