//! Pages visitées : la flèche « Retour » d'une fiche ramène à la page d'où l'on vient, même dans
//! un autre onglet, et pas toujours à la liste de l'onglet affiché. Les boutons « précédent » et
//! « suivant » de la souris suivent le même chemin (API 0.6).

use roselet_plugin_sdk::api::{History, Request, UiEvent};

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

fn remember(pages: &mut Vec<Page>, page: Page) {
    pages.push(page);
    let extra = pages.len().saturating_sub(MAX_TRAIL);
    pages.drain(..extra);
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
            remember(&mut self.trail, from);
            self.ahead.clear();
            return Vec::new();
        }
        remember(&mut self.ahead, from.clone());
        self.go_back(from)
    }

    /// Revient à la dernière page retenue, autre que `from`, qui existe encore.
    fn go_back(&mut self, from: Page) -> Vec<Request> {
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

    /// Pages que les boutons de la souris peuvent atteindre. Une saisie en cours garde les deux :
    /// le bouton ne fait alors rien, au lieu de quitter le plugin.
    pub(crate) fn history(&self) -> History {
        let here = self.current_page();
        let busy = self.is_typing();
        let any = |pages: &[Page]| pages.iter().any(|p| *p != here && self.exists(p));
        History {
            back: busy || !matches!(here, Page::List(_)) || any(&self.trail),
            forward: busy || any(&self.ahead),
        }
    }

    /// Un formulaire est ouvert, ou un secret montré une seule fois : rien ne doit l'effacer.
    fn is_typing(&self) -> bool {
        match self.current_page() {
            Page::Hooks => self.hooks.is_typing(),
            Page::Container(_) => {
                self.form.is_some() || self.detail.as_ref().is_some_and(|d| d.is_typing())
            }
            Page::List(Tab::Containers) => self.form.is_some(),
            _ => self.res.panel.is_some(),
        }
    }

    /// Bouton « précédent » ou « suivant » de la souris.
    pub(crate) fn navigate(&mut self, back: bool) -> Vec<Request> {
        if self.is_typing() {
            return Vec::new();
        }
        let from = self.current_page();
        // « Précédent » sur une fiche = sa flèche « Retour », avec les mêmes questions.
        let close = match &from {
            Page::Stack(_) if back || self.stack_dirty() => Some("stack-close"),
            Page::Hooks if back && self.hooks.shows_past() => Some("hook-back"),
            Page::Hooks if back => Some("hook-close"),
            Page::Container(_) if back => Some("close"),
            Page::Resource(..) if back => Some("res-back"),
            _ => None,
        };
        if let Some(id) = close {
            return self.on_ui(UiEvent::Click { id: id.into() });
        }
        if back {
            let requests = self.go_back(from.clone());
            if self.current_page() != from {
                remember(&mut self.ahead, from);
            }
            return requests;
        }
        while let Some(page) = self.ahead.pop() {
            if page != from && self.exists(&page) {
                remember(&mut self.trail, from);
                return self.show_page(page);
            }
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
