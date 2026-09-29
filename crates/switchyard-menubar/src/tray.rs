// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! macOS status item: owns the event loop and the menu.

use std::time::{Duration, Instant};

use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
use objc2_foundation::{MainThreadMarker, NSDate, NSDefaultRunLoopMode};
use tray_icon::menu::{IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use crate::app::App;
use crate::config::Config;
use crate::icon;
use crate::summary::Row;

const RESTART: &str = "restart-server";
const OPEN_CONFIG: &str = "open-config";
const OPEN_SETTINGS: &str = "open-settings";
const QUIT: &str = "quit";

/// How long the loop blocks waiting for a UI event before checking the clock.
const EVENT_POLL: f64 = 0.1;

/// Runs the status item until the user quits.
pub fn run(app: App) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("the menu bar must run on the main thread")?;
    let ns_app = NSApplication::sharedApplication(mtm);
    // Accessory keeps the process out of the Dock and the app switcher.
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let glyph = Icon::from_rgba(icon::glyph(), icon::SIZE, icon::SIZE)
        .map_err(|error| format!("build icon: {error}"))?;
    let tray = TrayIconBuilder::new()
        .with_icon(glyph)
        .with_icon_as_template(true)
        .with_tooltip("Switchyard")
        .with_menu(Box::new(menu(&app.refresh())?))
        .build()
        .map_err(|error| format!("create status item: {error}"))?;

    ns_app.finishLaunching();

    let interval = Duration::from_secs(app.config.refresh_seconds.max(5));
    let mut next = Instant::now() + interval;
    loop {
        pump_events(&ns_app);

        let mut redraw = false;
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            match event.id.as_ref() {
                QUIT => return Ok(()),
                RESTART => report(app.restart_server()),
                OPEN_CONFIG => report(app.open(&app.config.config_file)),
                OPEN_SETTINGS => report(app.open(&Config::default_path())),
                // Informational rows are disabled, so nothing else fires.
                _ => continue,
            }
            redraw = true;
        }

        if redraw || Instant::now() >= next {
            tray.set_menu(Some(Box::new(menu(&app.refresh())?)));
            next = Instant::now() + interval;
        }
    }
}

fn report(result: Result<(), String>) {
    if let Err(error) = result {
        eprintln!("switchyard-menubar: {error}");
    }
}

/// Builds the whole menu: the summary rows, then the fixed actions.
fn menu(rows: &[Row]) -> Result<Menu, String> {
    let menu = Menu::new();
    let append = |item: &dyn IsMenuItem| {
        menu.append(item)
            .map_err(|error| format!("build menu: {error}"))
    };

    for row in rows {
        match row {
            Row::Separator => append(&PredefinedMenuItem::separator())?,
            // Rows are labels, not commands, so they are disabled.
            Row::Label(text) => append(&MenuItem::new(text, false, None))?,
        }
    }
    append(&PredefinedMenuItem::separator())?;
    for (id, text) in [
        (RESTART, "Restart server"),
        (OPEN_CONFIG, "Open server config…"),
        (OPEN_SETTINGS, "Open menu bar settings…"),
        (QUIT, "Quit"),
    ] {
        append(&MenuItem::with_id(id, text, true, None))?;
    }
    Ok(menu)
}

/// Drains pending AppKit events, blocking briefly when there are none.
fn pump_events(ns_app: &NSApplication) {
    let mut expiration = Some(NSDate::dateWithTimeIntervalSinceNow(EVENT_POLL));
    while let Some(event) = unsafe {
        ns_app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            expiration.as_deref(),
            NSDefaultRunLoopMode,
            true,
        )
    } {
        ns_app.sendEvent(&event);
        // Only the first wait blocks; the rest drain what is already queued.
        expiration = Some(NSDate::distantPast());
    }
}
