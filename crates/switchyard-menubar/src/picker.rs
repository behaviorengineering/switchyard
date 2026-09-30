// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The "Change routing…" window. The user picks a route, its algorithm, and
//! a model for each role, and Apply checks, saves, and restarts the server.
//!
//! The window only collects choices. `server_config` edits the config,
//! `models` lists models, and `server` checks, saves, and restarts, so all of
//! that runs without a GUI. Model lists, Keychain access, and Apply run on
//! worker threads, which send their results through a channel that the menu
//! bar's event loop drains by calling [`Picker::poll`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSButton, NSColor, NSComboBox, NSComboBoxDelegate,
    NSControl, NSControlTextEditingDelegate, NSFont, NSPopUpButton, NSSecureTextField, NSTextField,
    NSTextFieldDelegate, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString, ns_string,
};

use crate::config::Config;
use crate::models::{self, ListError};
use crate::server;
use crate::server_config::{ALGORITHMS, Choice, Client, Role, Route, ServerConfig, Tier};

// Control tags. Role rows use `CLIENT_TAG + row` for the client popup and
// `MODEL_TAG + row` for the model box. A pick from the model list arrives as
// `SELECTED_TAG + row`.
const ROUTE_TAG: isize = 1;
const ALGORITHM_TAG: isize = 2;
const SAVE_KEY_TAG: isize = 3;
const APPLY_TAG: isize = 4;
const CLIENT_TAG: isize = 100;
const MODEL_TAG: isize = 200;
const SELECTED_TAG: isize = 300;

const WIDTH: f64 = 780.0;
const MARGIN: f64 = 20.0;
const FIELD_X: f64 = 110.0;
const FIELD_WIDTH: f64 = WIDTH - FIELD_X - MARGIN;
const CLIENT_WIDTH: f64 = 290.0;
const MODEL_X: f64 = FIELD_X + CLIENT_WIDTH + 10.0;
const MODEL_WIDTH: f64 = WIDTH - MODEL_X - MARGIN;
/// Height of one role row: the popup and combo box, then a two-line note
/// under them.
const ROLE_HEIGHT: f64 = 66.0;
/// Height of the algorithm's description: up to two lines, then its roles.
const SUMMARY_HEIGHT: f64 = 60.0;
/// Height of the result area, which fits a wrapped `--dry-run` error.
const STATUS_HEIGHT: f64 = 124.0;

define_class!(
    /// Receives every control's action and text change, and queues the
    /// control's tag for [`Picker::poll`]. The picker handles the tags later,
    /// outside AppKit's callback, so an event that AppKit sends while the
    /// picker updates its controls only adds a tag and does not reenter it.
    // SAFETY: NSObject has no subclassing requirements, and `ControlTarget`
    // does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SwitchyardPickerControlTarget"]
    #[ivars = RefCell<Vec<isize>>]
    struct ControlTarget;

    impl ControlTarget {
        // SAFETY: AppKit calls an action method with the control that sent it.
        #[unsafe(method(controlChanged:))]
        fn control_changed(&self, sender: &NSControl) {
            self.ivars().borrow_mut().push(sender.tag());
        }
    }

    unsafe impl NSObjectProtocol for ControlTarget {}

    unsafe impl NSControlTextEditingDelegate for ControlTarget {
        // SAFETY: the signature matches the protocol method.
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, notification: &NSNotification) {
            let control = notification
                .object()
                .and_then(|object| object.downcast::<NSControl>().ok());
            if let Some(control) = control {
                self.ivars().borrow_mut().push(control.tag());
            }
        }
    }

    unsafe impl NSTextFieldDelegate for ControlTarget {}

    unsafe impl NSComboBoxDelegate for ControlTarget {
        // SAFETY: the signature matches the protocol method.
        #[unsafe(method(comboBoxSelectionDidChange:))]
        fn combo_box_selection_did_change(&self, notification: &NSNotification) {
            let control = notification
                .object()
                .and_then(|object| object.downcast::<NSControl>().ok());
            if let Some(control) = control {
                self.ivars()
                    .borrow_mut()
                    .push(control.tag() - MODEL_TAG + SELECTED_TAG);
            }
        }
    }
);

impl ControlTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RefCell::new(Vec::new()));
        // SAFETY: NSObject's `init` has this signature.
        unsafe { msg_send![super(this), init] }
    }
}

/// A result that a worker thread sends back to the window.
enum Done {
    Listed {
        client: String,
        result: Result<Vec<String>, ListError>,
    },
    KeyNotSaved(String),
    Applied(Result<String, String>),
}

/// One client's model list.
enum Listing {
    Loading,
    Loaded(Vec<String>),
    Failed(ListError),
}

/// The controls of one role row.
struct RoleRow {
    client: Retained<NSPopUpButton>,
    model: Retained<NSComboBox>,
    note: Retained<NSTextField>,
}

/// The controls that the picker reads or updates after it lays them out.
struct Controls {
    route: Retained<NSPopUpButton>,
    algorithm: Retained<NSPopUpButton>,
    rows: Vec<RoleRow>,
    key_label: Retained<NSTextField>,
    key: Retained<NSSecureTextField>,
    save_key: Retained<NSButton>,
    status: Retained<NSTextField>,
    apply: Retained<NSButton>,
}

/// The picker window and what the user has chosen in it.
pub struct Picker {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    target: Retained<ControlTarget>,
    settings: Config,
    config: Option<ServerConfig>,
    routes: Vec<Route>,
    clients: Vec<Client>,
    route: usize,
    algorithm: usize,
    roles: Vec<Role>,
    /// One choice per role, in role order.
    choices: Vec<Choice>,
    /// The latest choice for each tier on this route. When the next algorithm
    /// has no role for a tier, its choice stays here, so switching back
    /// restores it. `select_route` clears the map.
    by_tier: HashMap<Tier, Choice>,
    /// Model lists by client name, kept while the app runs.
    listings: HashMap<String, Listing>,
    status: String,
    /// Whether an Apply is running.
    busy: bool,
    sender: Sender<Done>,
    receiver: Receiver<Done>,
    controls: Option<Controls>,
}

impl Picker {
    pub fn new(mtm: MainThreadMarker, settings: &Config) -> Self {
        // SAFETY: the window is not released when closed, because `Picker`
        // owns it and shows it again from the menu.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, WIDTH, 400.0),
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(ns_string!("Change routing"));
        let (sender, receiver) = channel();
        Self {
            mtm,
            window,
            target: ControlTarget::new(mtm),
            settings: settings.clone(),
            config: None,
            routes: Vec::new(),
            clients: Vec::new(),
            route: 0,
            algorithm: 0,
            roles: Vec::new(),
            choices: Vec::new(),
            by_tier: HashMap::new(),
            listings: HashMap::new(),
            status: String::new(),
            busy: false,
            sender,
            receiver,
            controls: None,
        }
    }

    /// Rereads the server config and brings the window to the front.
    pub fn show(&mut self) {
        if !self.busy {
            self.listings
                .retain(|_, listing| !matches!(listing, Listing::Failed(_)));
            let route = self.routes.get(self.route).map(|route| route.key.clone());
            self.load(route.as_deref());
        }
        let first = self.controls.is_none();
        self.layout();
        if first {
            self.window.center();
        }
        // An accessory app must activate itself before its window can take
        // keyboard focus. `activate` needs macOS 14, so use the older call.
        #[allow(deprecated)]
        NSApplication::sharedApplication(self.mtm).activateIgnoringOtherApps(true);
        self.window.makeKeyAndOrderFront(None);
    }

    /// Handles queued control events and finished background work.
    pub fn poll(&mut self) {
        let tags = std::mem::take(&mut *self.target.ivars().borrow_mut());
        for tag in tags {
            self.on_control(tag);
        }
        while let Ok(done) = self.receiver.try_recv() {
            self.on_done(done);
        }
    }

    fn load(&mut self, route: Option<&str>) {
        let path = &self.settings.config_file;
        let loaded = std::fs::read_to_string(path)
            .map_err(|error| format!("read {}: {error}", path.display()))
            .and_then(|text| ServerConfig::parse(&text));
        match loaded {
            Ok(config) => {
                self.routes = config.routes();
                self.clients = config.clients();
                self.route = route
                    .and_then(|key| self.routes.iter().position(|route| route.key == key))
                    .unwrap_or(0);
                self.config = Some(config);
                self.select_route();
                if self.routes.is_empty() {
                    self.status = format!(
                        "{} has no routes to change.",
                        self.settings.config_file.display()
                    );
                }
            }
            Err(error) => {
                self.config = None;
                self.routes.clear();
                self.clients.clear();
                self.roles.clear();
                self.choices.clear();
                self.status = error;
            }
        }
    }

    /// Shows the selected route's current algorithm and models.
    fn select_route(&mut self) {
        self.by_tier.clear();
        let (Some(config), Some(route)) = (&self.config, self.routes.get(self.route)) else {
            self.roles.clear();
            self.choices.clear();
            return;
        };
        match config.algorithm(&route.key) {
            Some(current) => {
                self.algorithm = ALGORITHMS
                    .iter()
                    .position(|algorithm| algorithm.kind == current.kind)
                    .unwrap_or(0);
                self.roles = config.roles(&route.key, current);
                self.choices = config.choices(&route.key);
                self.status.clear();
            }
            None => {
                self.algorithm = 0;
                self.roles = config.roles(&route.key, &ALGORITHMS[0]);
                self.choices = vec![Choice::default(); self.roles.len()];
                self.status = format!(
                    "{} is a {} route, which this window cannot show. Applying replaces its \
                     settings with the algorithm you choose.",
                    route.id, route.kind
                );
            }
        }
        self.fill_clients();
        self.list_models();
    }

    /// Switches the algorithm. Each new role starts from the latest choice
    /// for its tier on this route, so the capable model stays the capable one.
    /// Choices for tiers the new algorithm lacks stay in `by_tier`.
    fn select_algorithm(&mut self, index: usize) {
        self.read_models();
        for (role, choice) in self.roles.iter().zip(&self.choices) {
            if let Some(tier) = role.tier {
                self.by_tier.insert(tier, choice.clone());
            }
        }
        let (Some(config), Some(route), Some(algorithm)) = (
            &self.config,
            self.routes.get(self.route),
            ALGORITHMS.get(index),
        ) else {
            return;
        };
        let roles = config.roles(&route.key, algorithm);
        self.choices = roles
            .iter()
            .map(|role| {
                role.tier
                    .and_then(|tier| self.by_tier.get(&tier).cloned())
                    .unwrap_or_default()
            })
            .collect();
        self.roles = roles;
        self.algorithm = index;
        self.fill_clients();
        self.list_models();
        self.layout();
    }

    /// Gives every role without a client the first role's client.
    fn fill_clients(&mut self) {
        let fallback = self
            .choices
            .iter()
            .map(|choice| &choice.client)
            .find(|client| !client.is_empty())
            .or_else(|| self.clients.first().map(|client| &client.name))
            .cloned()
            .unwrap_or_default();
        for choice in &mut self.choices {
            if choice.client.is_empty() {
                choice.client = fallback.clone();
            }
        }
    }

    /// Lists the models of every client the rows use that has no list yet.
    /// Clients that share a `base_url` are listed on one thread, so the
    /// Keychain is read once per gateway.
    fn list_models(&mut self) {
        let mut groups: HashMap<String, Vec<Client>> = HashMap::new();
        for choice in &self.choices {
            if self.listings.contains_key(&choice.client) {
                continue;
            }
            if let Some(client) = self.clients.iter().find(|c| c.name == choice.client) {
                let group = groups.entry(client.base_url.clone()).or_default();
                if !group.contains(client) {
                    group.push(client.clone());
                }
            }
        }
        for clients in groups.into_values() {
            for client in &clients {
                self.listings.insert(client.name.clone(), Listing::Loading);
            }
            let sender = self.sender.clone();
            std::thread::spawn(move || {
                for (client, result) in clients.iter().zip(models::list_all(&clients)) {
                    let _ = sender.send(Done::Listed {
                        client: client.name.clone(),
                        result,
                    });
                }
            });
        }
    }

    fn on_control(&mut self, tag: isize) {
        let Some(controls) = &self.controls else {
            return;
        };
        match tag {
            ROUTE_TAG => {
                if let Some(index) = selected(&controls.route)
                    && index != self.route
                {
                    self.route = index;
                    self.select_route();
                    self.layout();
                }
            }
            ALGORITHM_TAG => {
                if let Some(index) = selected(&controls.algorithm)
                    && index != self.algorithm
                {
                    self.select_algorithm(index);
                }
            }
            SAVE_KEY_TAG => self.save_key(),
            APPLY_TAG => self.apply(),
            _ if (CLIENT_TAG..MODEL_TAG).contains(&tag) => {
                let row = tag.abs_diff(CLIENT_TAG);
                let client = controls
                    .rows
                    .get(row)
                    .and_then(|ui| selected(&ui.client))
                    .and_then(|index| self.clients.get(index))
                    .map(|client| client.name.clone());
                if let (Some(client), Some(choice)) = (client, self.choices.get_mut(row)) {
                    choice.client = client;
                    self.list_models();
                    self.update_row(row);
                }
            }
            _ if (MODEL_TAG..SELECTED_TAG).contains(&tag) => {
                let row = tag.abs_diff(MODEL_TAG);
                if let (Some(ui), Some(choice)) =
                    (controls.rows.get(row), self.choices.get_mut(row))
                {
                    choice.model = ui.model.stringValue().to_string();
                }
                self.update_row(row);
            }
            _ if tag >= SELECTED_TAG => {
                // The box shows the picked model only after this event, so
                // read the picked item rather than the box's text.
                let row = tag.abs_diff(SELECTED_TAG);
                let picked = controls
                    .rows
                    .get(row)
                    .and_then(|ui| ui.model.objectValueOfSelectedItem())
                    .and_then(|value| value.downcast::<NSString>().ok());
                if let (Some(picked), Some(choice)) = (picked, self.choices.get_mut(row)) {
                    choice.model = picked.to_string();
                    self.update_row(row);
                }
            }
            _ => {}
        }
    }

    fn on_done(&mut self, done: Done) {
        match done {
            Done::Listed { client, result } => {
                let listing = match result {
                    Ok(models) => Listing::Loaded(models),
                    Err(error) => Listing::Failed(error),
                };
                self.listings.insert(client, listing);
                self.update_rows();
            }
            Done::KeyNotSaved(error) => self.set_status(error),
            Done::Applied(result) => {
                self.busy = false;
                match result {
                    Ok(message) => {
                        let unpriced = self.unpriced_models();
                        let route = self.routes.get(self.route).map(|route| route.key.clone());
                        self.load(route.as_deref());
                        self.layout();
                        self.set_status(format!("{message}{unpriced}"));
                    }
                    Err(error) => self.set_status(format!("Not saved. {error}")),
                }
            }
        }
    }

    /// Returns a note for each chosen model that has no price in menubar.toml.
    fn unpriced_models(&self) -> String {
        let mut notes = String::new();
        let mut seen = Vec::new();
        for choice in &self.choices {
            let model = choice.model.trim();
            if !self.settings.prices.contains_key(model) && !seen.contains(&model) {
                seen.push(model);
                notes.push_str(&format!(
                    "\nmenubar.toml has no price for {model}, so savings stay hidden until you \
                     add one."
                ));
            }
        }
        notes
    }

    fn save_key(&mut self) {
        let (Some(controls), Some(base_url)) = (&self.controls, self.key_url().map(str::to_string))
        else {
            return;
        };
        let key = controls.key.stringValue().to_string();
        controls.key.setStringValue(ns_string!(""));
        if key.trim().is_empty() {
            self.set_status("Paste a key into the field first.".to_string());
            return;
        }
        let clients: Vec<Client> = self
            .clients
            .iter()
            .filter(|client| client.base_url == base_url)
            .cloned()
            .collect();
        for client in &clients {
            self.listings.insert(client.name.clone(), Listing::Loading);
        }
        self.update_rows();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            if let Err(error) = models::save_key(&base_url, &key) {
                let _ = sender.send(Done::KeyNotSaved(error));
            }
            for client in clients {
                let result = models::list(&client, Some(key.trim()));
                let _ = sender.send(Done::Listed {
                    client: client.name,
                    result,
                });
            }
        });
    }

    fn apply(&mut self) {
        if self.busy {
            return;
        }
        self.read_models();
        let (Some(route), Some(algorithm)) =
            (self.routes.get(self.route), ALGORITHMS.get(self.algorithm))
        else {
            return;
        };
        let route = route.key.clone();
        let choices = self.choices.clone();
        let settings = self.settings.clone();
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let result = server::apply(&settings, &route, algorithm, &choices);
            let _ = sender.send(Done::Applied(result));
        });
        self.busy = true;
        self.set_status("Checking the config with switchyard-server --dry-run…".to_string());
    }

    /// Copies the typed model IDs into the choices.
    fn read_models(&mut self) {
        let Some(controls) = &self.controls else {
            return;
        };
        for (row, choice) in controls.rows.iter().zip(&mut self.choices) {
            choice.model = row.model.stringValue().to_string();
        }
    }

    fn set_status(&mut self, status: String) {
        self.status = status;
        if let Some(controls) = &self.controls {
            controls
                .status
                .setStringValue(&NSString::from_str(&self.status));
            controls
                .apply
                .setEnabled(!self.busy && self.config.is_some());
        }
    }

    fn update_rows(&self) {
        for row in 0..self.choices.len() {
            self.update_row(row);
        }
        let Some(controls) = &self.controls else {
            return;
        };
        let key_url = self.key_url();
        let hidden = key_url.is_none();
        controls.key_label.setHidden(hidden);
        controls.key.setHidden(hidden);
        controls.save_key.setHidden(hidden);
        if let Some(url) = key_url {
            controls
                .key_label
                .setStringValue(&NSString::from_str(&format!(
                    "Key for {url}. The app saves it in your login Keychain."
                )));
        }
    }

    /// The `base_url` the key field saves a key for: that of the first row
    /// whose list found no key or had its key rejected.
    fn key_url(&self) -> Option<&str> {
        self.choices
            .iter()
            .find_map(|choice| match self.listings.get(&choice.client)? {
                Listing::Failed(ListError::NoKey | ListError::Rejected(_)) => self
                    .clients
                    .iter()
                    .find(|client| client.name == choice.client)
                    .map(|client| client.base_url.as_str()),
                _ => None,
            })
    }

    /// Fills a row's model list with the models that match its text.
    fn update_row(&self, row: usize) {
        let (Some(controls), Some(choice)) = (&self.controls, self.choices.get(row)) else {
            return;
        };
        let Some(ui) = controls.rows.get(row) else {
            return;
        };
        ui.model.removeAllItems();
        let note = match self.listings.get(&choice.client) {
            None | Some(Listing::Loading) => "Loading models…".to_string(),
            Some(Listing::Failed(error)) => error.message(),
            Some(Listing::Loaded(listed)) => {
                let query = choice.model.trim();
                // A complete ID shows the whole list, so another model is
                // one click away.
                let shown: Vec<&str> = if listed.iter().any(|model| model == query) {
                    listed.iter().map(String::as_str).collect()
                } else {
                    models::matching(listed, query)
                };
                for model in &shown {
                    // SAFETY: the combo box stores NSString values.
                    unsafe { ui.model.addItemWithObjectValue(&NSString::from_str(model)) };
                }
                if query.is_empty() || shown.len() == listed.len() {
                    format!("{} models. Type to filter.", listed.len())
                } else if shown.is_empty() {
                    "No listed model matches. Apply uses the ID as typed.".to_string()
                } else {
                    format!("{} of {} models match.", shown.len(), listed.len())
                }
            }
        };
        ui.note.setStringValue(&NSString::from_str(&note));
    }

    /// Rebuilds the window's controls for the current route and algorithm.
    fn layout(&mut self) {
        let mtm = self.mtm;
        let height = 2.0 * MARGIN
            + 34.0
            + 32.0
            + SUMMARY_HEIGHT
            + ROLE_HEIGHT * self.roles.len() as f64
            + 52.0
            + STATUS_HEIGHT
            + 32.0;
        let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, WIDTH, height));
        // Controls are placed from the top; AppKit's origin is bottom left.
        let mut top = MARGIN;
        let mut next = |row_height: f64| {
            let y = height - top - row_height;
            top += row_height;
            y
        };

        let y = next(34.0);
        view.addSubview(&self.label("Route", rect(MARGIN, y + 12.0, 80.0, 18.0)));
        let routes: Vec<String> = self.routes.iter().map(|route| route.id.clone()).collect();
        let route = self.popup(
            &routes,
            self.route,
            rect(FIELD_X, y + 8.0, FIELD_WIDTH, 26.0),
        );
        route.setTag(ROUTE_TAG);
        view.addSubview(&route);

        let y = next(32.0);
        view.addSubview(&self.label("Algorithm", rect(MARGIN, y + 10.0, 80.0, 18.0)));
        let kinds: Vec<String> = ALGORITHMS.iter().map(|a| a.kind.to_string()).collect();
        let algorithm = self.popup(
            &kinds,
            self.algorithm,
            rect(FIELD_X, y + 6.0, FIELD_WIDTH, 26.0),
        );
        algorithm.setTag(ALGORITHM_TAG);
        view.addSubview(&algorithm);

        let y = next(SUMMARY_HEIGHT);
        let roles: Vec<&str> = self.roles.iter().map(|role| role.label.as_str()).collect();
        let summary = format!(
            "{}\nRoles: {}.",
            ALGORITHMS.get(self.algorithm).map_or("", |a| a.summary),
            roles.join(", ")
        );
        let summary = self.wrapping(
            &summary,
            rect(FIELD_X, y + 4.0, FIELD_WIDTH, SUMMARY_HEIGHT - 8.0),
        );
        view.addSubview(&summary);

        let clients: Vec<String> = self
            .clients
            .iter()
            .map(|client| format!("{} ({})", client.name, client.format))
            .collect();
        let mut rows = Vec::with_capacity(self.roles.len());
        for (row, (role, choice)) in self.roles.iter().zip(&self.choices).enumerate() {
            let y = next(ROLE_HEIGHT);
            let tag = isize::try_from(row).unwrap_or(0);
            view.addSubview(&self.label(&role.label, rect(MARGIN, y + 42.0, 86.0, 18.0)));
            let selected = self
                .clients
                .iter()
                .position(|client| client.name == choice.client)
                .unwrap_or(0);
            let client = self.popup(
                &clients,
                selected,
                rect(FIELD_X, y + 38.0, CLIENT_WIDTH, 26.0),
            );
            client.setTag(CLIENT_TAG + tag);
            view.addSubview(&client);

            let model = NSComboBox::initWithFrame(
                NSComboBox::alloc(mtm),
                rect(MODEL_X, y + 38.0, MODEL_WIDTH, 26.0),
            );
            model.setStringValue(&NSString::from_str(&choice.model));
            model.setPlaceholderString(Some(ns_string!("Type to search, or enter a model ID")));
            model.setNumberOfVisibleItems(14);
            model.setCompletes(false);
            model.setTag(MODEL_TAG + tag);
            // SAFETY: the target lives as long as the window.
            unsafe { model.setDelegate(Some(ProtocolObject::from_ref(&*self.target))) };
            view.addSubview(&model);

            let note = self.wrapping("", rect(MODEL_X + 2.0, y + 4.0, MODEL_WIDTH - 2.0, 30.0));
            note.setFont(Some(&NSFont::systemFontOfSize(
                NSFont::smallSystemFontSize(),
            )));
            note.setTextColor(Some(&NSColor::secondaryLabelColor()));
            view.addSubview(&note);
            rows.push(RoleRow {
                client,
                model,
                note,
            });
        }

        let y = next(52.0);
        let key_label = self.label("", rect(FIELD_X, y + 30.0, FIELD_WIDTH, 16.0));
        view.addSubview(&key_label);
        let key = NSSecureTextField::initWithFrame(
            NSSecureTextField::alloc(mtm),
            rect(FIELD_X, y + 4.0, FIELD_WIDTH - 110.0, 22.0),
        );
        key.setPlaceholderString(Some(ns_string!("Paste the key")));
        view.addSubview(&key);
        let save_key = self.button(
            "Save key",
            SAVE_KEY_TAG,
            rect(WIDTH - MARGIN - 100.0, y, 100.0, 30.0),
        );
        view.addSubview(&save_key);

        let y = next(STATUS_HEIGHT);
        let status = self.wrapping(
            &self.status,
            rect(MARGIN, y + 4.0, WIDTH - 2.0 * MARGIN, STATUS_HEIGHT - 8.0),
        );
        status.setSelectable(true);
        view.addSubview(&status);

        let apply = self.button(
            "Apply",
            APPLY_TAG,
            rect(WIDTH - MARGIN - 100.0, MARGIN - 4.0, 100.0, 32.0),
        );
        apply.setEnabled(!self.busy && self.config.is_some());
        view.addSubview(&apply);

        // Keep the window's top edge in place as its height changes.
        let frame = self.window.frame();
        let top_left = NSPoint::new(frame.origin.x, frame.origin.y + frame.size.height);
        self.window.setContentSize(NSSize::new(WIDTH, height));
        self.window.setContentView(Some(&view));
        self.window.setFrameTopLeftPoint(top_left);

        self.controls = Some(Controls {
            route,
            algorithm,
            rows,
            key_label,
            key,
            save_key,
            status,
            apply,
        });
        self.update_rows();
    }

    fn label(&self, text: &str, frame: NSRect) -> Retained<NSTextField> {
        let label = NSTextField::labelWithString(&NSString::from_str(text), self.mtm);
        label.setFrame(frame);
        label
    }

    fn wrapping(&self, text: &str, frame: NSRect) -> Retained<NSTextField> {
        let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), self.mtm);
        label.setFrame(frame);
        label
    }

    fn popup(&self, items: &[String], selected: usize, frame: NSRect) -> Retained<NSPopUpButton> {
        let popup =
            NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(self.mtm), frame, false);
        for item in items {
            popup.addItemWithTitle(&NSString::from_str(item));
        }
        popup.selectItemAtIndex(isize::try_from(selected).unwrap_or(0));
        // SAFETY: `ControlTarget` implements `controlChanged:` and lives as
        // long as the window.
        unsafe {
            popup.setTarget(Some(&self.target));
            popup.setAction(Some(sel!(controlChanged:)));
        }
        popup
    }

    fn button(&self, title: &str, tag: isize, frame: NSRect) -> Retained<NSButton> {
        // SAFETY: `ControlTarget` implements `controlChanged:` and lives as
        // long as the window.
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(title),
                Some(&self.target),
                Some(sel!(controlChanged:)),
                self.mtm,
            )
        };
        button.setFrame(frame);
        button.setTag(tag);
        button
    }
}

/// The selected item of a popup, if any.
fn selected(popup: &NSPopUpButton) -> Option<usize> {
    usize::try_from(popup.indexOfSelectedItem()).ok()
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}
