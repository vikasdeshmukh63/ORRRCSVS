use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::ledger::SpendLedger;
use crate::manifest::{ProviderManifest, load_manifest, save_manifest};
use crate::types::{
    ProviderConfig, ProviderError, ProviderHealth, ProviderId, ProviderLifecycle, ProviderResult, ToolProvider,
};

#[derive(Clone)]
pub struct ProviderEntry {
    pub id: ProviderId,
    pub lifecycle: ProviderLifecycle,
    pub manifest: ProviderManifest,
    pub provider: Arc<dyn ToolProvider>,
    pub ledger: Arc<SpendLedger>,
    pub last_balance_usd: Option<f64>,
    pub last_error: Option<String>,
}

impl ProviderEntry {
    pub fn should_contribute_tools(&self) -> bool {
        self.manifest.enabled
            && self.manifest.installed
            && matches!(
                self.lifecycle,
                ProviderLifecycle::Connected | ProviderLifecycle::Configured
            )
    }
}

/// Universal provider registry — YepAPI is one entry among equals.
pub struct ProviderRegistry {
    workspace_root: PathBuf,
    inner: RwLock<HashMap<ProviderId, ProviderEntry>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            workspace_root: PathBuf::new(),
            inner: RwLock::new(HashMap::new()),
        }
    }

    pub fn with_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            inner: RwLock::new(HashMap::new()),
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn register(&self, provider: Arc<dyn ToolProvider>) -> ProviderResult<()> {
        let id = provider.id().to_owned();
        let mut manifest = load_manifest(&self.workspace_root, &id);
        if !manifest.installed {
            manifest.installed = true;
            if manifest.lifecycle == ProviderLifecycle::Uninstalled {
                manifest.lifecycle = ProviderLifecycle::Installed;
            }
            save_manifest(&self.workspace_root, &manifest)?;
        }
        let ledger_path = self
            .workspace_root
            .join(".orca")
            .join("providers")
            .join(&id)
            .join("usage.jsonl");
        let ledger = Arc::new(SpendLedger::open(ledger_path)?);
        let entry = ProviderEntry {
            id: id.clone(),
            lifecycle: manifest.lifecycle,
            manifest,
            provider,
            ledger,
            last_balance_usd: None,
            last_error: None,
        };
        self.inner.write().expect("provider registry").insert(id, entry);
        Ok(())
    }

    pub fn entries(&self) -> Vec<ProviderEntry> {
        self.inner.read().expect("provider registry").values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<ProviderEntry> {
        self.inner.read().expect("provider registry").get(id).cloned()
    }

    pub fn enable(&self, id: &str) -> ProviderResult<()> {
        self.update_manifest(id, |m| {
            m.enabled = true;
            if matches!(
                m.lifecycle,
                ProviderLifecycle::Installed | ProviderLifecycle::Disabled | ProviderLifecycle::Uninstalled
            ) {
                m.lifecycle = ProviderLifecycle::Configured;
            }
            // Keep Connected / Error / Connecting as-is.
        })?;
        if let Some(entry) = self.inner.write().expect("provider registry").get_mut(id) {
            entry.manifest.enabled = true;
            if matches!(
                entry.lifecycle,
                ProviderLifecycle::Installed | ProviderLifecycle::Disabled | ProviderLifecycle::Uninstalled
            ) {
                entry.lifecycle = ProviderLifecycle::Configured;
            }
        }
        Ok(())
    }

    pub fn disable(&self, id: &str) -> ProviderResult<()> {
        {
            let mut guard = self.inner.write().expect("provider registry");
            let entry = guard.get_mut(id).ok_or_else(|| ProviderError::NotInstalled(id.into()))?;
            entry.lifecycle = ProviderLifecycle::Disconnecting;
            // Best-effort shutdown; ignore errors so disable never bricks the IDE.
            let provider = entry.provider.clone();
            drop(guard);
            let _ = futures_block_on(async move { provider.shutdown().await });
        }
        self.update_manifest(id, |m| {
            m.enabled = false;
            m.lifecycle = ProviderLifecycle::Disabled;
        })?;
        if let Some(entry) = self.inner.write().expect("provider registry").get_mut(id) {
            entry.lifecycle = ProviderLifecycle::Disabled;
            entry.manifest.enabled = false;
        }
        Ok(())
    }

    pub fn uninstall(&self, id: &str, delete_credentials: bool) -> ProviderResult<bool> {
        let _ = self.disable(id);
        self.update_manifest(id, |m| {
            m.installed = false;
            m.enabled = false;
            m.tools_enabled.clear();
            m.lifecycle = ProviderLifecycle::Uninstalled;
            m.delete_credentials_on_uninstall = delete_credentials;
        })?;
        self.inner.write().expect("provider registry").remove(id);
        Ok(delete_credentials)
    }

    pub async fn configure(&self, id: &str, config: ProviderConfig) -> ProviderResult<()> {
        let entry = self.get(id).ok_or_else(|| ProviderError::NotInstalled(id.into()))?;
        entry.provider.initialize(config.clone()).await?;
        self.update_manifest(id, |m| {
            for (k, v) in config.values {
                // Never persist secrets into on-disk manifests.
                if k.eq_ignore_ascii_case("api_key") || k.eq_ignore_ascii_case("apiKey") {
                    continue;
                }
                m.config.insert(k, v);
            }
            m.lifecycle = ProviderLifecycle::Configured;
            m.installed = true;
        })?;
        if let Some(entry) = self.inner.write().expect("provider registry").get_mut(id) {
            entry.lifecycle = ProviderLifecycle::Configured;
            entry.manifest.lifecycle = ProviderLifecycle::Configured;
        }
        Ok(())
    }

    pub async fn connect(&self, id: &str) -> ProviderResult<ProviderHealth> {
        let entry = self.get(id).ok_or_else(|| ProviderError::NotInstalled(id.into()))?;
        if !entry.manifest.enabled {
            return Err(ProviderError::Disabled(id.into()));
        }
        {
            let mut guard = self.inner.write().expect("provider registry");
            if let Some(e) = guard.get_mut(id) {
                e.lifecycle = ProviderLifecycle::Connecting;
            }
        }
        match entry.provider.health_check().await {
            Ok(mut health) => {
                health.status = ProviderLifecycle::Connected;
                let mut guard = self.inner.write().expect("provider registry");
                if let Some(e) = guard.get_mut(id) {
                    e.lifecycle = ProviderLifecycle::Connected;
                    e.last_balance_usd = health.balance_usd;
                    e.last_error = None;
                    e.manifest.lifecycle = ProviderLifecycle::Connected;
                    e.manifest.enabled = true;
                    let _ = save_manifest(&self.workspace_root, &e.manifest);
                }
                Ok(health)
            }
            Err(error) => {
                let mut guard = self.inner.write().expect("provider registry");
                if let Some(e) = guard.get_mut(id) {
                    e.lifecycle = ProviderLifecycle::Error;
                    e.last_error = Some(error.to_string());
                    e.manifest.lifecycle = ProviderLifecycle::Error;
                    let _ = save_manifest(&self.workspace_root, &e.manifest);
                }
                Err(error)
            }
        }
    }

    pub async fn health(&self, id: &str) -> ProviderResult<ProviderHealth> {
        let entry = self.get(id).ok_or_else(|| ProviderError::NotInstalled(id.into()))?;
        entry.provider.health_check().await
    }

    pub fn set_tools_enabled(&self, id: &str, tools: Vec<String>) -> ProviderResult<()> {
        self.update_manifest(id, |m| {
            m.tools_enabled = tools;
        })
    }

    fn update_manifest(&self, id: &str, f: impl FnOnce(&mut ProviderManifest)) -> ProviderResult<()> {
        let mut guard = self.inner.write().expect("provider registry");
        let entry = guard.get_mut(id).ok_or_else(|| ProviderError::NotInstalled(id.into()))?;
        f(&mut entry.manifest);
        save_manifest(&self.workspace_root, &entry.manifest)?;
        Ok(())
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn futures_block_on<F: std::future::Future + Send + 'static>(fut: F) -> F::Output
where
    F::Output: Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(fut))
        }
        _ => {
            // Current-thread runtimes cannot `block_in_place`; shut down on a dedicated thread.
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("provider shutdown runtime");
                let _ = tx.send(rt.block_on(fut));
            });
            rx.recv().expect("provider shutdown thread")
        }
    }
}
