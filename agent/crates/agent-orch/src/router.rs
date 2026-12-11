//! Chooses the provider and model each role runs on, so a cheap model can research while a strong one reviews.

use std::collections::HashMap;
use std::sync::Arc;

use agent_core::{AgentSettings, Provider};

use crate::role::AgentRole;

#[derive(Clone)]
pub struct RouteTarget {
    pub provider: Arc<dyn Provider>,
    pub model: String,
}

#[derive(Clone)]
pub struct ModelRouter {
    default: RouteTarget,
    routes: HashMap<AgentRole, RouteTarget>,
}

impl ModelRouter {
    /// Every role uses `default` until a route is added for it.
    pub fn new(default: RouteTarget) -> Self {
        Self { default, routes: HashMap::new() }
    }

    pub fn with_route(mut self, role: AgentRole, target: RouteTarget) -> Self {
        self.routes.insert(role, target);
        self
    }

    pub fn resolve(&self, role: AgentRole) -> &RouteTarget {
        self.routes.get(&role).unwrap_or(&self.default)
    }

    /// One provider for everything, with the model overridden for each role listed in `settings.role_models`.
    /// Unknown role names are ignored.
    pub fn from_settings(settings: &AgentSettings, provider: Arc<dyn Provider>) -> Self {
        let default = RouteTarget { provider: provider.clone(), model: settings.model.clone() };
        let mut router = Self::new(default);
        for (name, model) in &settings.role_models {
            if let Some(role) = AgentRole::parse(name) {
                router = router.with_route(role, RouteTarget { provider: provider.clone(), model: model.clone() });
            }
        }
        router
    }
}
