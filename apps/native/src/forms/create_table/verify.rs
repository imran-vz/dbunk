//! An opt-in check using the real editor, platform text metrics and a virtual
//! GPUI window. All input goes directly to that window on the test dispatcher.
use super::*;
use anyhow::{Result, ensure};
use gpui::{HeadlessAppContext, Keystroke, WindowHandle, px, size};
use std::sync::Arc;

fn draw(app: &mut HeadlessAppContext, window: WindowHandle<Designer>) -> Result<()> {
    app.run_until_parked();
    app.update_window(window.into(), |_, win, cx| win.draw(cx).clear(cx))
}

fn key(app: &mut HeadlessAppContext, window: WindowHandle<Designer>, key: &str) -> Result<()> {
    let stroke = Keystroke::parse(key)?;
    app.update_window(window.into(), |_, win, cx| {
        win.dispatch_keystroke(stroke, cx)
    })?;
    draw(app, window)
}

fn capture(app: &mut HeadlessAppContext, window: WindowHandle<Designer>, name: &str) -> Result<()> {
    let Some(path) = std::env::var_os("DBUNK_DESIGNER_SCREENSHOTS") else {
        return Ok(());
    };
    let pixels = app.capture_screenshot(window.into())?;
    let output = std::fs::File::create_new(std::path::PathBuf::from(path).join(name))?;
    let mut png = png::Encoder::new(output, pixels.width(), pixels.height());
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()?.write_image_data(pixels.as_raw())?;
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    let mut app = HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        Arc::new(crate::app_assets::AppAssets),
        gpui_platform::current_headless_renderer,
    );
    app.update(crate::init_editor)?;
    for (width, height) in [(1050., 610.), (580., 350.)] {
        let budget = Rc::new(Cell::new(0));
        let receipt = Rc::new(RefCell::new(Vec::new()));
        let window = app.open_window(size(px(width), px(height)), |win, cx| {
            win.set_rem_size(px(crate::style::REM));
            let target = Target {
                id: "example".into(),
                name: "Workshop".into(),
                engine: "PostgreSQL".into(),
                environment: DevelopmentEnvironment::Development,
                read_only: false,
                dialect: Dialect::Postgres,
                namespace: "public".into(),
            };
            let view = Designer::open(target, &budget, win, cx).unwrap();
            view.update(cx, |d, cx| d.focus(win, cx));
            let events = receipt.clone();
            cx.subscribe(&view, move |_, event: &Event, _| {
                if let Event::Open { sql, .. } = event {
                    events.borrow_mut().push(sql.clone());
                }
            })
            .detach();
            view
        })?;
        draw(&mut app, window)?;
        window.update(&mut app, |d, w, cx| {
            d.activate(Action::Open, w, cx);
            assert!(d.error.is_some());
            d.name
                .field
                .update(cx, |f, cx| f.set_value("orders".into(), w, cx))
                .unwrap();
        })?;
        draw(&mut app, window)?;
        key(&mut app, window, "tab")?;
        key(&mut app, window, "enter")?;
        window.update(&mut app, |d, w, cx| {
            assert_eq!(d.rows.len(), 2, "Tab from table name must reach Add column");
            assert!(d.rows[1].name.field.focus_handle(cx).is_focused(w));
            d.rows[1]
                .name
                .field
                .update(cx, |f, cx| f.set_value("customer_id".into(), w, cx))
                .unwrap();
            d.rows[1]
                .ty
                .field
                .update(cx, |f, cx| f.set_value("bigint".into(), w, cx))
                .unwrap();
            d.activate(Action::Default(0), w, cx);
            d.activate(Action::Null(1), w, cx);
            d.activate(Action::Add, w, cx);
            d.rows[2]
                .name
                .field
                .update(cx, |f, cx| f.set_value("total".into(), w, cx))
                .unwrap();
            d.rows[2]
                .ty
                .field
                .update(cx, |f, cx| f.set_value("numeric(12,2)".into(), w, cx))
                .unwrap();
            d.activate(Action::Null(2), w, cx);
            d.activate(Action::Default(2), w, cx);
            d.rows[2]
                .value
                .field
                .update(cx, |f, cx| f.set_value("0".into(), w, cx))
                .unwrap();
            w.focus(&d.rows[2].name.field.focus_handle(cx), cx);
        })?;
        draw(&mut app, window)?;
        key(&mut app, window, "tab")?;
        capture(
            &mut app,
            window,
            if width > 800. {
                "wide.png"
            } else {
                "narrow.png"
            },
        )?;
        window.update(&mut app, |d, w, cx| {
            assert!(d.rows[2].ty.field.focus_handle(cx).is_focused(w));
        })?;
        for _ in 0..4 {
            key(&mut app, window, "tab")?;
        }
        window.update(&mut app, |d, w, cx| {
            assert!(d.rows[2].value.field.focus_handle(cx).is_focused(w));
            if width < 800. {
                assert_eq!(
                    d.navigation.scroll.max_offset().x,
                    px(0.),
                    "Editing a default should not hide the name or row actions"
                );
            }
        })?;
        capture(
            &mut app,
            window,
            if width > 800. {
                "wide-default.png"
            } else {
                "narrow-default.png"
            },
        )?;
        ensure!(receipt.borrow().is_empty());
        // Cycle backward from the first input to the fixed footer.
        window.update(&mut app, |d, w, cx| {
            w.focus(&d.namespace.field.focus_handle(cx), cx)
        })?;
        draw(&mut app, window)?;
        key(&mut app, window, "shift-tab")?;
        key(&mut app, window, "enter")?;
        let sql = receipt.borrow();
        ensure!(
            sql.len() == 1
                && sql[0].contains("GENERATED BY DEFAULT AS IDENTITY")
                && sql[0].contains("pg_catalog.numeric(12,2) NOT NULL DEFAULT 0"),
            "Expected a single typed draft, received {sql:?}"
        );
        drop(sql);
        if width < 800. {
            window.update(&mut app, |d, w, cx| {
                for _ in 0..12 {
                    d.activate(Action::Add, w, cx);
                }
            })?;
            draw(&mut app, window)?;
            window.update(&mut app, |d, w, cx| {
                assert!(d.navigation.scroll.offset().y < px(0.));
                assert!(
                    d.rows
                        .last()
                        .unwrap()
                        .name
                        .field
                        .focus_handle(cx)
                        .is_focused(w)
                );
            })?;
            capture(&mut app, window, "long.png")?;
        }
        window.update(&mut app, |_, w, _| w.remove_window())?;
        app.run_until_parked();
        ensure!(budget.get() == 0, "Designer memory lease leaked");
        println!("PASS: {width} x {height} column grid, keyboard and SQL draft");
    }
    Ok(())
}
