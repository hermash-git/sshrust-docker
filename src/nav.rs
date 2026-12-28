//! Pages visitées : la flèche « Retour » d'une fiche ramène à la page d'où l'on vient, même dans
//! un autre onglet, et pas toujours à la liste de l'onglet affiché.

use roselet_plugin_sdk::api::{Request, UiEvent};

use crate::{DockerPlugin, Tab};

/// Pages retenues.
const MAX_TRAIL: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Page {
    List(Tab),
    Container(String),
    Stack(String),
    /// « Git et webhooks ».
    Hooks,
    Resource(Tab, String),
}

/// Fermeture d'une fiche, avec ou sans abandon des modifications.
pub(crate) fn is_back(event: &UiEvent) -> bool {
    matches!(event, UiEvent::Click { id }
        if matches!(id.as_str(), "close" | "hook-close" | "stack-close" | "stack-leave-yes" | "res-back"))
}

impl DockerPlugin {
    pub(crate) fn current_page(&self) -> Page {
        match self.tab {
            Tab::Containers => self.detail.as_ref().map(|d| Page::Container(d.id.clone())),
            Tab::Compose if self.hooks.is_open() => Some(Page::Hooks),
            Tab::Compose => self
                .stacks
                .open_name()
                .map(|name| Page::Stack(name.to_owned())),
            tab => self.res.open.clone().map(|id| Page::Resource(tab, id)),
        }
        .unwrap_or(Page::List(self.tab))
    }

    /// Après un geste parti de la page `from` : la retient, ou y revient.
    pub(crate) fn moved(&mut self, from: Page, back: bool) -> Vec<Request> {
        if self.current_page() == from {
            return Vec::new();
        }
        if !back {
            self.trail.push(from);
            let extra = self.trail.len().saturating_sub(MAX_TRAIL);
            self.trail.drain(..extra);
            return Vec::new();
        }
        while let Some(page) = self.trail.pop() {
            if page == from || !self.exists(&page) {
                continue;
            }
            if page == self.current_page() {
                break;
            }
            return self.show_page(page);
        }
        Vec::new()
    }

    /// Un conteneur ou une stack a pu disparaître depuis. Une autre stack aux modifications non
    /// enregistrées n'est jamais remplacée.
    fn exists(&self, page: &Page) -> bool {
        match page {
            Page::List(_) | Page::Hooks => true,
            Page::Container(id) => self.container(id).is_some(),
            Page::Stack(name) => {
                self.stacks.open_name() == Some(name.as_str())
                    || (!self.stack_dirty() && self.projects.iter().any(|p| p.name == *name))
            }
            Page::Resource(tab, id) => self.knows_resource(*tab, id),
        }
    }

    fn show_page(&mut self, page: Page) -> Vec<Request> {
        match page {
            Page::List(tab) => {
                self.hooks.close();
                self.open_tab(tab)
            }
            Page::Container(id) => {
                let mut requests = self.open_tab(Tab::Containers);
                requests.extend(self.open_container(id));
                requests
            }
            Page::Hooks => {
                let mut requests = self.open_tab(Tab::Compose);
                requests.extend(self.open_hooks(None));
                requests
            }
            Page::Stack(name) => {
                self.hooks.close();
                let mut requests = self.open_tab(Tab::Compose);
                if self.stacks.open_name() != Some(name.as_str()) {
                    requests.extend(self.open_stack(&name));
                }
                requests
            }
            Page::Resource(tab, id) => {
                let mut requests = self.open_tab(tab);
                requests.extend(self.open_resource(&id));
                requests
            }
        }
    }
}
