//! An opt-in check of connection import and the project folder scan, in
//! offscreen GPUI windows. It creates a new private profile in a temporary
//! directory with plain SQLite credentials, so it never opens a saved
//! profile, the Keychain, the clipboard, a file panel or a database.
use super::{project_scan::ProjectScan, *};
use anyhow::{Result, anyhow, ensure};
use dbunk_lib::backend::project_scan;
use gpui::{AnyWindowHandle, HeadlessAppContext, Keystroke, WindowHandle, px, size};
use std::{cell::Cell, path::Path, rc::Rc, time::Duration};

const NEON: &str = "ep-cool-darkness-123456.us-east-2.aws.neon.tech";
const SUPABASE: &str = "aws-0-ap-south-1.pooler.supabase.com";

fn draw(app: &mut HeadlessAppContext, window: AnyWindowHandle) -> Result<()> {
    app.run_until_parked();
    app.update_window(window, |_, win, cx| win.draw(cx).clear(cx))
}

fn capture(app: &mut HeadlessAppContext, window: AnyWindowHandle, name: &str) -> Result<()> {
    draw(app, window)?;
    let Some(path) = std::env::var_os("DBUNK_IMPORT_SCREENSHOTS") else {
        return Ok(());
    };
    let pixels = app.capture_screenshot(window)?;
    let output = std::fs::File::create_new(std::path::PathBuf::from(path).join(name))?;
    let mut png = png::Encoder::new(output, pixels.width(), pixels.height());
    png.set_color(png::ColorType::Rgba);
    png.set_depth(png::BitDepth::Eight);
    png.write_header()?.write_image_data(pixels.as_raw())?;
    Ok(())
}

/// Backend work finishes on the tokio runtime; poll the window until it has.
fn settle<V: gpui::Render + 'static>(
    app: &mut HeadlessAppContext,
    window: WindowHandle<V>,
    mut done: impl FnMut(&V) -> bool,
) -> Result<()> {
    for _ in 0..500 {
        draw(app, window.into())?;
        if window.update(app, |view, _, _| done(view))? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(anyhow!("Timed out waiting for the backend"))
}

fn import(
    app: &mut HeadlessAppContext,
    window: WindowHandle<Form>,
    text: &str,
) -> Result<(String, Tone)> {
    let result = window.update(app, |form, win, cx| {
        form.import_text(text, win, cx);
        (form.message.clone().unwrap_or_default(), form.tone)
    })?;
    draw(app, window.into())?;
    Ok(result)
}

fn values(
    app: &mut HeadlessAppContext,
    window: WindowHandle<Form>,
    keys: &[&str],
) -> Result<Vec<String>> {
    window.update(app, |form, _, cx| {
        keys.iter().map(|key| form.value(key, cx)).collect()
    })
}

fn write_project(root: &Path) -> Result<()> {
    std::fs::create_dir_all(root.join("prisma"))?;
    std::fs::create_dir_all(root.join("apps/api"))?;
    std::fs::write(
        root.join(".env.local"),
        format!(
            "# Created by Vercel CLI\n\
             DATABASE_URL=\"postgres://neondb_owner:fake1@ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech/neondb?sslmode=require\"\n\
             DATABASE_URL_UNPOOLED=\"postgresql://neondb_owner:fake1@{NEON}/neondb?sslmode=require\"\n\
             KV_URL=\"rediss://default:fake2@eu1-fit-cat-30000.upstash.io:6379\"\n\
             KV_REST_API_URL=\"https://eu1-fit-cat-30000.upstash.io\"\n"
        ),
    )?;
    std::fs::write(
        root.join(".env.production"),
        format!(
            "DATABASE_URL=postgresql://postgres.abcdefghijklmnopqrst:fake3@{SUPABASE}:6543/postgres\n\
             DIRECT_URL=postgresql://postgres:fake3@db.abcdefghijklmnopqrst.supabase.co:5432/postgres\n\
             MYSQL_URL=mysql://app:fake4@aws.connect.psdb.cloud/shop?ssl-mode=verify-identity\n"
        ),
    )?;
    std::fs::write(
        root.join("prisma/.env"),
        "DATABASE_URL=\"prisma+postgres://accelerate.prisma-data.net/?api_key=FAKE\"\n",
    )?;
    std::fs::write(
        root.join("apps/api/.env"),
        "DATABASE_URL=postgresql://postgres:fake5@postgres.railway.internal:5432/railway\n\
         LOCAL_DB=postgres://dbunk:fake6@127.0.0.1:5432/app_dev\n\
         BUILT=postgres://${PGUSER}:${PGPASSWORD}@db.example/app\n",
    )?;
    Ok(())
}

fn check_form(app: &mut HeadlessAppContext, host: &Arc<Host>) -> Result<()> {
    let retained = Rc::new(Cell::new(0));
    let opened = host.clone();
    let window = app.open_window(size(px(1100.), px(760.)), move |win, cx| {
        win.set_rem_size(px(crate::style::REM));
        let form = cx.new(|cx| Form::connection(opened, None, retained, win, cx));
        form.update(cx, |form, cx| form.focus(win, cx));
        form
    })?;
    draw(app, window.into())?;
    ensure!(
        window.update(app, |form, _, _| form.engine_selectable())?,
        "A general profile offers every engine"
    );

    // A Supabase transaction pooler line, pasted straight from a .env file.
    let line = format!(
        "DATABASE_URL=\"postgresql://postgres.abcdefghijklmnopqrst:fake@{SUPABASE}:6543/postgres\""
    );
    let (note, tone) = import(app, window, &line)?;
    ensure!(tone == Tone::Info, "Supabase import failed: {note}");
    ensure!(note.starts_with("Supabase connection imported."), "{note}");
    ensure!(note.contains("port 5432"), "{note}");
    ensure!(
        values(
            app,
            window,
            &["host", "port", "user", "database", "name", "password"]
        )? == [
            SUPABASE,
            "5432",
            "postgres.abcdefghijklmnopqrst",
            "postgres",
            "Supabase abcdefghijklmnopqrst",
            "fake"
        ],
        "Supabase fields differ"
    );
    ensure!(
        window.update(app, |form, _, _| form.tls)? == DevelopmentTlsMode::VerifyFull,
        "A Supabase pooler defaults to Verify full"
    );
    capture(app, window.into(), "form-supabase.png")?;

    // A pooled Neon URL with no sslmode moves to the direct endpoint, and
    // the name the first import chose follows the new provider.
    let (note, tone) = import(
        app,
        window,
        "postgres://neondb_owner:fake@ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech/neondb",
    )?;
    ensure!(tone == Tone::Info, "Neon import failed: {note}");
    ensure!(
        values(app, window, &["host", "port", "name"])? == [NEON, "5432", "Neon neondb"],
        "Neon fields differ"
    );
    ensure!(
        window.update(app, |form, _, _| form.tls)? == DevelopmentTlsMode::VerifyFull,
        "Neon defaults to Verify full"
    );
    capture(app, window.into(), "form-neon.png")?;

    // An explicit weaker sslmode in the string is the user's choice.
    import(
        app,
        window,
        &format!("postgres://u:fake@{NEON}/neondb?sslmode=require"),
    )?;
    ensure!(
        window.update(app, |form, _, _| form.tls)? == DevelopmentTlsMode::Require,
        "An explicit sslmode is kept"
    );

    // A Redis URL switches the engine and drops the PostgreSQL password.
    let (note, tone) = import(
        app,
        window,
        "KV_URL=rediss://default:token@eu1-fit-cat-30000.upstash.io:6379",
    )?;
    ensure!(tone == Tone::Info, "Upstash import failed: {note}");
    ensure!(note.starts_with("Upstash connection imported."), "{note}");
    ensure!(
        window.update(app, |form, _, _| form.engine)? == engine::Engine::Redis,
        "The engine follows the pasted string"
    );
    ensure!(
        values(app, window, &["host", "port", "password", "name"])?
            == ["eu1-fit-cat-30000.upstash.io", "6379", "token", "Upstash"],
        "Upstash fields differ"
    );
    capture(app, window.into(), "form-upstash.png")?;

    // Dead ends explain themselves and change nothing.
    let (note, tone) = import(
        app,
        window,
        "prisma+postgres://accelerate.prisma-data.net/?api_key=FAKE",
    )?;
    ensure!(tone == Tone::Error && note.contains("Accelerate"), "{note}");
    ensure!(!note.contains("FAKE"), "The key must not be echoed");
    ensure!(
        window.update(app, |form, _, _| form.engine)? == engine::Engine::Redis,
        "A refused import leaves the form alone"
    );
    capture(app, window.into(), "form-prisma.png")?;

    // A name the user typed survives the next import.
    window.update(app, |form, win, cx| {
        form.replace_field("name", "Cache".into(), win, cx)
    })?;
    import(
        app,
        window,
        "rediss://default:token@eu1-fit-cat-30000.upstash.io:6379",
    )?;
    ensure!(
        values(app, window, &["name"])? == ["Cache"],
        "A typed name is kept"
    );

    // An unrecognised host imports as before, with no provider line.
    let (note, tone) = import(app, window, "mysql://root:fake@db.internal.example/shop")?;
    ensure!(
        tone == Tone::Info && note.starts_with("Connection imported."),
        "{note}"
    );
    ensure!(
        window.update(app, |form, _, _| form.engine)? == engine::Engine::MySql,
        "MySQL URL selects MySQL"
    );
    Ok(())
}

fn check_scan(
    app: &mut HeadlessAppContext,
    host: &Arc<Host>,
    runtime: &tokio::runtime::Runtime,
    project: &Path,
) -> Result<()> {
    for (width, height, name) in [(1100., 620., "wide"), (640., 520., "narrow")] {
        let report = project_scan::scan(project).map_err(|error| anyhow!(error))?;
        ensure!(report.candidates.len() == 10, "Unexpected scan size");
        let opened = host.clone();
        let window = app.open_window(size(px(width), px(height)), move |win, cx| {
            win.set_rem_size(px(crate::style::REM));
            let view = ProjectScan::show(opened, "Acme".into(), report, cx);
            view.update(cx, |view, cx| view.focus(win, cx));
            view
        })?;
        capture(app, window.into(), &format!("scan-{name}.png"))?;
        ensure!(
            window.update(app, |view, _, _| view.progress())? == (5, 0, None, false),
            "Neon, Upstash, Supabase, PlanetScale and the local database start selected"
        );
        if name == "narrow" {
            continue;
        }
        // Tab reaches the first checkbox; Space clears it.
        for key in ["tab", "space"] {
            let stroke = Keystroke::parse(key)?;
            app.update_window(window.into(), |_, win, cx| {
                win.dispatch_keystroke(stroke, cx)
            })?;
            draw(app, window.into())?;
        }
        ensure!(
            window.update(app, |view, _, _| view.progress().0)? == 4,
            "Space on a focused row toggles it"
        );
        capture(app, window.into(), "scan-toggled.png")?;
        window.update(app, |view, win, cx| view.press_add(win, cx))?;
        settle(app, window, |view| !view.progress().3)?;
        let (_, saved, error, _) = window.update(app, |view, _, _| view.progress())?;
        ensure!(error.is_none(), "Save failed: {error:?}");
        ensure!(saved == 4, "Saved {saved} of 4");
        capture(app, window.into(), "scan-added.png")?;
    }
    let backend = host.backend.clone();
    let saved = runtime
        .block_on(async move { backend.development_connections().await })
        .map_err(|error| anyhow!(error))?;
    let mut summary: Vec<_> = saved
        .iter()
        .map(|c| {
            format!(
                "{} | {} | {} | {:?} | {}",
                c.name,
                c.engine,
                c.settings
                    .as_ref()
                    .map_or_else(String::new, |s| s.endpoint().label()),
                c.environment,
                c.organization.project
            )
        })
        .collect();
    summary.sort();
    for line in &summary {
        println!("saved: {line}");
    }
    ensure!(summary.len() == 4, "Expected four saved connections");
    ensure!(
        summary
            .iter()
            .any(|line| line.contains(&format!("{SUPABASE}:5432/postgres"))
                && line.contains("Production")),
        "Supabase is saved on its session port as Production"
    );
    ensure!(
        summary.iter().all(|line| line.ends_with("| Acme")),
        "Every connection joins the sidebar project"
    );
    Ok(())
}

/// A new private directory for the profile and the sample project, removed
/// when the check ends.
struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir()
            .canonicalize()?
            .join(format!("dbunk-import-check-{}", std::process::id()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn run() -> Result<()> {
    let scratch = Scratch::new()?;
    let project = scratch.0.join("acme-web");
    write_project(&project)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let profile = scratch.0.join("profile");
    let backend = runtime
        .block_on(async {
            let backend = Backend::create_native_profile(&profile).await?;
            backend
                .configure_development_credentials(DevelopmentStorageMode::PlainSqlite, None)
                .await?;
            Ok::<_, String>(backend)
        })
        .map_err(|error| anyhow!(error))?;
    let host = Host::new(backend, runtime.handle().clone());
    let mut app = HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        Arc::new(crate::app_assets::AppAssets),
        gpui_platform::current_headless_renderer,
    );
    app.update(crate::init_editor)?;
    check_form(&mut app, &host)?;
    check_scan(&mut app, &host, &runtime, &project)?;
    println!("Connection import and project scan checks passed");
    Ok(())
}
