//! The app's asset source: Zed's bundled assets plus dbunk's own engine and
//! provider logos, which are embedded from the repository's `logos/`
//! directory.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

/// Embeds `logos/<path>` from the repository under the asset path
/// `logos/<path>`.
macro_rules! logos {
    ($($path:literal),* $(,)?) => {
        &[$((
            concat!("logos/", $path),
            include_bytes!(concat!("../../../logos/", $path)).as_slice(),
        )),*]
    };
}

const LOGOS: &[(&str, &[u8])] = logos![
    "postgres.svg",
    "mysql.svg",
    "clickhouse.svg",
    "redis.svg",
    "sqlite-mark.svg",
    "providers/supabase.svg",
    "providers/neon.svg",
    "providers/prisma.svg",
    "providers/vercel.svg",
    "providers/fly.svg",
    "providers/railway.svg",
    "providers/render.svg",
    "providers/planetscale.svg",
    "providers/upstash.svg",
    "providers/aws.svg",
    "providers/azure.svg",
    "providers/digitalocean.svg",
    "providers/timescale.svg",
    "providers/cockroach.svg",
    "providers/astra.svg",
];

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match LOGOS.iter().find(|(logo, _)| *logo == path) {
            Some((_, data)) => Ok(Some(Cow::Borrowed(data))),
            None => assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = assets::Assets.list(path)?;
        paths.extend(
            LOGOS
                .iter()
                .filter(|(logo, _)| logo.starts_with(path))
                .map(|(logo, _)| SharedString::from(*logo)),
        );
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resvg::usvg;

    #[test]
    fn engine_logos_load_and_parse_as_svg() {
        for engine in ["PostgreSQL", "MySQL", "SQLite", "ClickHouse", "Redis"] {
            let path = crate::style::engine_logo(engine).expect("engine has a logo");
            let data = AppAssets.load(path).unwrap().expect("logo is embedded");
            usvg::Tree::from_data(&data, &usvg::Options::default())
                .unwrap_or_else(|error| panic!("{path} does not parse: {error}"));
        }
        assert_eq!(crate::style::engine_logo("Unknown"), None);
    }

    #[test]
    fn every_embedded_logo_parses_and_provider_paths_resolve() {
        for (path, data) in LOGOS {
            usvg::Tree::from_data(data, &usvg::Options::default())
                .unwrap_or_else(|error| panic!("{path} does not parse: {error}"));
        }
        use dbunk_lib::backend::connection_provider::Provider;
        for provider in [
            Provider::Supabase,
            Provider::Neon,
            Provider::Prisma,
            Provider::Vercel,
            Provider::Fly,
            Provider::Railway,
            Provider::Render,
            Provider::PlanetScale,
            Provider::Upstash,
            Provider::RedisCloud,
            Provider::ClickHouseCloud,
            Provider::Aws,
            Provider::Azure,
            Provider::DigitalOcean,
            Provider::Timescale,
            Provider::Cockroach,
            Provider::Astra,
        ] {
            let path = crate::style::provider_logo(provider).expect("provider has a logo");
            assert!(AppAssets.load(path).unwrap().is_some(), "{path}");
        }
        // No mark yet: these fall back to the engine's.
        assert_eq!(crate::style::provider_logo(Provider::Aiven), None);
    }

    #[test]
    fn other_paths_fall_through_to_zed_assets() {
        assert!(AppAssets.load("icons/check.svg").unwrap().is_some());
        assert!(
            AppAssets
                .list("logos/")
                .unwrap()
                .contains(&SharedString::from("logos/redis.svg"))
        );
    }
}
