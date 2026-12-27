//! In-pane search bar (`Ctrl+Shift+F`): a compact glass OSD overlay
//! driving VTE's native regex search (`search_set_regex`,
//! `search_find_previous` / `search_find_next`).

use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use vte4::prelude::*;

const PCRE2_CASELESS: u32 = 0x0000_0008;
const PCRE2_MULTILINE: u32 = 0x0000_0400;
const PCRE2_UTF: u32 = 0x0008_0000;

#[derive(Clone)]
pub struct SearchBar {
    root: gtk::Box,
    entry: gtk::Entry,
    case_btn: gtk::ToggleButton,
    terminal: vte4::Terminal,
    pane_root: glib::WeakRef<gtk::Overlay>,
}

impl SearchBar {
    pub fn new(terminal: &vte4::Terminal, pane_root: &gtk::Overlay) -> Self {
        terminal.set_scrollback_lines(10_000);
        terminal.search_set_wrap_around(true);

        let entry = gtk::Entry::builder()
            .placeholder_text("Find…")
            .width_chars(20)
            .primary_icon_name("stashee-search-symbolic")
            .build();
        entry.add_css_class("search-entry");

        let case_btn = gtk::ToggleButton::with_label("Aa");
        case_btn.add_css_class("flat");
        case_btn.add_css_class("pane-control-btn");
        case_btn.set_tooltip_text(Some("Match case"));

        let prev_btn = gtk::Button::from_icon_name("stashee-up-symbolic");
        prev_btn.add_css_class("flat");
        prev_btn.add_css_class("pane-control-btn");
        prev_btn.set_tooltip_text(Some("Previous match (Enter)"));

        let next_btn = gtk::Button::from_icon_name("stashee-down-symbolic");
        next_btn.add_css_class("flat");
        next_btn.add_css_class("pane-control-btn");
        next_btn.set_tooltip_text(Some("Next match (Shift+Enter)"));

        let close_btn = gtk::Button::from_icon_name("stashee-close-symbolic");
        close_btn.add_css_class("flat");
        close_btn.add_css_class("pane-control-btn");
        close_btn.set_tooltip_text(Some("Close (Esc)"));

        let root = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        root.add_css_class("search-bar");
        root.set_halign(gtk::Align::End);
        root.set_valign(gtk::Align::Start);
        root.set_margin_top(10);
        root.set_margin_end(10);
        root.set_visible(false);
        root.append(&entry);
        root.append(&case_btn);
        root.append(&prev_btn);
        root.append(&next_btn);
        root.append(&close_btn);

        let bar = Self {
            root,
            entry: entry.clone(),
            case_btn: case_btn.clone(),
            terminal: terminal.clone(),
            pane_root: pane_root.downgrade(),
        };

        {
            let bar = bar.clone();
            entry.connect_changed(move |_| bar.apply_query());
        }
        {
            let bar = bar.clone();
            case_btn.connect_toggled(move |_| bar.apply_query());
        }
        {
            let bar = bar.clone();
            prev_btn.connect_clicked(move |_| bar.find_previous());
        }
        {
            let bar = bar.clone();
            next_btn.connect_clicked(move |_| bar.find_next());
        }
        {
            let bar = bar.clone();
            close_btn.connect_clicked(move |_| bar.close());
        }

        let keys = gtk::EventControllerKey::new();
        {
            let bar = bar.clone();
            keys.connect_key_pressed(move |_, keyval, _, state| match keyval {
                gdk::Key::Escape => {
                    bar.close();
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    if state.contains(gdk::ModifierType::SHIFT_MASK) {
                        bar.find_next();
                    } else {
                        bar.find_previous();
                    }
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            });
        }
        entry.add_controller(keys);

        bar
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn open(&self) {
        self.root.set_visible(true);
        if let Some(pane) = self.pane_root.upgrade() {
            pane.add_css_class("pane-searching");
        }
        self.entry.grab_focus();
        self.entry.select_region(0, -1);
        if !self.entry.text().is_empty() {
            self.apply_query();
        }
    }

    pub fn close(&self) {
        self.root.set_visible(false);
        if let Some(pane) = self.pane_root.upgrade() {
            pane.remove_css_class("pane-searching");
        }
        self.entry.remove_css_class("error");
        self.terminal.search_set_regex(None, 0);
        self.terminal.grab_focus();
    }

    fn apply_query(&self) {
        let query = self.entry.text();
        if query.is_empty() {
            self.terminal.search_set_regex(None, 0);
            self.entry.remove_css_class("error");
            return;
        }
        let escaped = glib::Regex::escape_string(&query);
        let mut flags = PCRE2_MULTILINE | PCRE2_UTF;
        if !self.case_btn.is_active() {
            flags |= PCRE2_CASELESS;
        }
        match vte4::Regex::for_search(&escaped, flags) {
            Ok(regex) => {
                self.terminal.search_set_regex(Some(&regex), 0);
                self.update_match_state(self.terminal.search_find_previous());
            }
            Err(err) => {
                tracing::warn!("search regex failed: {err}");
                self.entry.add_css_class("error");
            }
        }
    }

    fn find_previous(&self) {
        if !self.entry.text().is_empty() {
            self.update_match_state(self.terminal.search_find_previous());
        }
    }

    fn find_next(&self) {
        if !self.entry.text().is_empty() {
            self.update_match_state(self.terminal.search_find_next());
        }
    }

    fn update_match_state(&self, found: bool) {
        if found {
            self.entry.remove_css_class("error");
        } else {
            self.entry.add_css_class("error");
        }
    }
}
