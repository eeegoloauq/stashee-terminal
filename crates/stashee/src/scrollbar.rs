//! Thin overlay scrollbar for terminal panes.
//!
//! Plain local panes bind directly to VTE's own vertical adjustment.
//! Stashed local panes run inside tmux (which owns the scrollback on
//! VTE's alternate screen), so the scrollbar synchronizes lazily with
//! the local tmux server on hover, wheel scroll, and thumb drag — zero
//! background polling when idle. Alternate-screen apps (`vim`, `htop`,
//! `agy`) have no tmux history, so the bar hides itself automatically.

use std::cell::{Cell, RefCell};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;

use stashee_core::tmux::{self, ScrollInfo};

/// Debounce after wheel scrolls before re-querying tmux so rapid wheel
/// ticks coalesce into one lookup.
const WHEEL_SYNC_DEBOUNCE: Duration = Duration::from_millis(60);
/// Throttle while dragging the thumb so tmux gets smooth updates without
/// spawning a subprocess on every motion pixel.
const DRAG_SEND_INTERVAL: Duration = Duration::from_millis(35);

/// Attach an overlay scrollbar to `root` for local panes. SSH panes
/// skip it to avoid network round-trips on hover/drag.
pub fn attach(
    root: &gtk::Overlay,
    terminal: &vte4::Terminal,
    session: &Rc<RefCell<String>>,
    stashed: bool,
    is_ssh: bool,
) {
    if is_ssh {
        return;
    }
    if stashed {
        attach_tmux(root, session);
    } else {
        attach_plain(root, terminal);
    }
}

fn build_widget(adjustment: Option<&gtk::Adjustment>) -> gtk::Scrollbar {
    let bar = gtk::Scrollbar::new(gtk::Orientation::Vertical, adjustment);
    bar.add_css_class("pane-scrollbar");
    bar.set_halign(gtk::Align::End);
    bar.set_valign(gtk::Align::Fill);
    // Clear the top-right hover control pill so they never overlap.
    bar.set_margin_top(46);
    bar.set_margin_bottom(8);
    bar.set_margin_end(3);
    bar.set_focusable(false);
    bar
}

fn attach_plain(root: &gtk::Overlay, terminal: &vte4::Terminal) {
    let Some(adj) = terminal.vadjustment() else {
        return;
    };
    let bar = build_widget(Some(&adj));
    let sync_visible = {
        let bar = bar.downgrade();
        move |adj: &gtk::Adjustment| {
            if let Some(bar) = bar.upgrade() {
                let has_history = adj.upper() - adj.lower() > adj.page_size() + 0.5;
                bar.set_visible(has_history);
            }
        }
    };
    sync_visible(&adj);
    {
        let sync = sync_visible.clone();
        adj.connect_changed(move |adj| sync(adj));
    }
    root.add_overlay(&bar);
}

fn attach_tmux(root: &gtk::Overlay, session: &Rc<RefCell<String>>) {
    let adj = gtk::Adjustment::new(0.0, 0.0, 1.0, 1.0, 10.0, 1.0);
    let bar = build_widget(Some(&adj));
    bar.set_visible(false);
    root.add_overlay(&bar);

    let syncing = Rc::new(Cell::new(false));
    let last_info = Rc::new(Cell::new(None::<ScrollInfo>));
    let query_in_flight = Rc::new(Cell::new(false));
    let wheel_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let pending_line: Rc<Cell<Option<u64>>> = Rc::new(Cell::new(None));
    let drag_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));

    let refresh: Rc<dyn Fn()> = {
        let session = session.clone();
        let adj = adj.downgrade();
        let bar = bar.downgrade();
        let syncing = syncing.clone();
        let last_info = last_info.clone();
        let query_in_flight = query_in_flight.clone();
        Rc::new(move || {
            if query_in_flight.replace(true) {
                return;
            }
            let session_name = session.borrow().clone();
            let adj = adj.clone();
            let bar = bar.clone();
            let syncing = syncing.clone();
            let last_info = last_info.clone();
            let query_in_flight = query_in_flight.clone();
            glib::MainContext::default().spawn_local(async move {
                let info = gio::spawn_blocking(move || query_scroll_info(&session_name))
                    .await
                    .ok()
                    .flatten();
                query_in_flight.set(false);
                let (Some(adj), Some(bar)) = (adj.upgrade(), bar.upgrade()) else {
                    return;
                };
                apply_scroll_info(&adj, &bar, &syncing, &last_info, info);
            });
        })
    };

    // Refresh when the pointer enters the pane or the scrollbar itself.
    let pane_enter = gtk::EventControllerMotion::new();
    {
        let refresh = refresh.clone();
        pane_enter.connect_enter(move |_, _, _| refresh());
    }
    root.add_controller(pane_enter);

    let bar_enter = gtk::EventControllerMotion::new();
    {
        let refresh = refresh.clone();
        bar_enter.connect_enter(move |_, _, _| refresh());
    }
    bar.add_controller(bar_enter);

    // Track wheel scrolling without intercepting it from VTE/tmux.
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let refresh = refresh.clone();
        let wheel_timer = wheel_timer.clone();
        scroll.connect_scroll(move |_, _, _| {
            if let Some(id) = wheel_timer.borrow_mut().take() {
                id.remove();
            }
            let refresh = refresh.clone();
            let timer_slot = wheel_timer.clone();
            let id = glib::timeout_add_local_once(WHEEL_SYNC_DEBOUNCE, move || {
                timer_slot.borrow_mut().take();
                refresh();
            });
            *wheel_timer.borrow_mut() = Some(id);
            glib::Propagation::Proceed
        });
    }
    root.add_controller(scroll);

    // User dragged or clicked the scrollbar track: translate the GTK
    // adjustment value (0 = top, history_size = bottom) into tmux's
    // lines-from-bottom coordinate and send it coalesced off-thread.
    {
        let session = session.clone();
        let syncing = syncing.clone();
        let last_info = last_info.clone();
        let pending_line = pending_line.clone();
        let drag_timer = drag_timer.clone();
        let root_weak = root.downgrade();
        adj.connect_value_changed(move |adj| {
            if syncing.get() {
                return;
            }
            let Some(info) = last_info.get() else {
                return;
            };
            if info.alternate_on || info.history_size == 0 {
                return;
            }
            let pos_from_top = adj.value().round().clamp(0.0, info.history_size as f64) as u64;
            let lines_from_bottom = info.history_size.saturating_sub(pos_from_top);
            pending_line.set(Some(lines_from_bottom));

            if let Some(root) = root_weak.upgrade() {
                root.add_css_class("pane-scrolling");
            }

            if drag_timer.borrow().is_some() {
                return;
            }
            let session = session.clone();
            let pending_line = pending_line.clone();
            let drag_timer_slot = drag_timer.clone();
            let root_weak = root_weak.clone();
            let id = glib::timeout_add_local_once(DRAG_SEND_INTERVAL, move || {
                drag_timer_slot.borrow_mut().take();
                if let Some(root) = root_weak.upgrade() {
                    root.remove_css_class("pane-scrolling");
                }
                if let Some(line) = pending_line.take() {
                    let session_name = session.borrow().clone();
                    std::thread::spawn(move || send_scroll_to(&session_name, line));
                }
            });
            *drag_timer.borrow_mut() = Some(id);
        });
    }
}

fn apply_scroll_info(
    adj: &gtk::Adjustment,
    bar: &gtk::Scrollbar,
    syncing: &Cell<bool>,
    last_info: &Cell<Option<ScrollInfo>>,
    info: Option<ScrollInfo>,
) {
    last_info.set(info);
    let Some(info) = info else {
        bar.set_visible(false);
        return;
    };
    if info.alternate_on || info.history_size == 0 || info.pane_height == 0 {
        bar.set_visible(false);
        return;
    }
    let page = info.pane_height as f64;
    let upper = (info.history_size + info.pane_height) as f64;
    let value = info.history_size.saturating_sub(info.scroll_position) as f64;
    syncing.set(true);
    adj.configure(value, 0.0, upper, 1.0, (page - 1.0).max(1.0), page);
    syncing.set(false);
    bar.set_visible(true);
}

fn query_scroll_info(session: &str) -> Option<ScrollInfo> {
    let argv = tmux::scroll_info_argv(session);
    let out = Command::new(&argv[0]).args(&argv[1..]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    tmux::parse_scroll_info(&String::from_utf8_lossy(&out.stdout))
}

fn send_scroll_to(session: &str, lines_from_bottom: u64) {
    let argv = tmux::scroll_to_argv(session, lines_from_bottom);
    let _ = Command::new(&argv[0]).args(&argv[1..]).status();
}
