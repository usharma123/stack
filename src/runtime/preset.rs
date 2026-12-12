//! The service presets shared by init, lock resolution, port planning and the supervisor.

use super::catalog::Recipe;
use indexmap::IndexMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preset {
    CockroachDb,
    Nats,
    Postgres,
    Redis,
    SpiceDb,
}

pub type Secondary = IndexMap<String, u16>;
pub(crate) const SPICEDB_KEY: &str = "stack-dev-key";

impl Preset {
    pub(crate) const ALL: [Self; 5] = [Self::CockroachDb, Self::Nats, Self::Postgres, Self::Redis, Self::SpiceDb];

    pub(crate) fn find(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }

    pub(crate) fn names() -> String {
        Self::ALL.map(Self::name).join(", ")
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::CockroachDb => "cockroachdb",
            Self::Nats => "nats",
            Self::Postgres => "postgres",
            Self::Redis => "redis",
            Self::SpiceDb => "spicedb",
        }
    }

    pub(crate) fn recipe(self) -> Recipe {
        match self {
            Self::CockroachDb => Recipe::Cockroach,
            Self::Nats => Recipe::Nats,
            Self::Postgres => Recipe::Postgres,
            Self::Redis => Recipe::Valkey,
            Self::SpiceDb => Recipe::Spicedb,
        }
    }

    pub(crate) fn server(self) -> &'static str {
        match self {
            Self::Redis => "redis-server",
            _ => self.recipe().name(),
        }
    }

    pub(crate) fn stop_signal(self) -> i32 {
        match self {
            Self::Postgres => libc::SIGINT,
            _ => libc::SIGTERM,
        }
    }

    /// Roles are reserved under `<service>.<role>`. Defaults keep older launches readable.
    pub(crate) fn roles(self) -> &'static [(&'static str, u16)] {
        match self {
            Self::CockroachDb => &[("http", 8080)],
            Self::Nats => &[("monitor", 8222)],
            Self::SpiceDb => &[("http", 8443), ("metrics", 9090)],
            Self::Postgres | Self::Redis => &[],
        }
    }

    pub(crate) fn ports(self, service: &str, reservations: &IndexMap<String, u16>) -> Secondary {
        self.roles().iter().filter_map(|(role, _)| {
            Some((role.to_string(), *reservations.get(&format!("{service}.{role}"))?))
        }).collect()
    }

    pub(crate) fn port(self, secondary: &Secondary, role: &str) -> u16 {
        secondary.get(role).copied().unwrap_or_else(|| {
            self.roles().iter().find(|(r, _)| *r == role).expect("preset declares this port").1
        })
    }

    /// Fleet listings need only the primary address, even when a preset has a second URL.
    pub(crate) fn endpoint(self, port: u16) -> (&'static str, String) {
        match self {
            Self::Postgres => ("DATABASE_URL", format!("postgresql://postgres@127.0.0.1:{port}/postgres")),
            Self::Redis => ("REDIS_URL", format!("redis://127.0.0.1:{port}")),
            Self::CockroachDb => ("COCKROACH_URL", format!("postgresql://root@127.0.0.1:{port}/defaultdb?sslmode=disable")),
            Self::Nats => ("NATS_URL", format!("nats://127.0.0.1:{port}")),
            Self::SpiceDb => ("SPICEDB_ENDPOINT", format!("127.0.0.1:{port}")),
        }
    }

    /// The connection variables a preset exports for its ports, as the 0.1.x presets did. A project's
    /// own `[env]` value for one of them wins.
    pub(crate) fn exports(self, port: u16, secondary: &Secondary) -> Vec<(&'static str, String)> {
        let r = |name: &str| self.port(secondary, name);
        match self {
            Self::Postgres => vec![
                self.endpoint(port),
                ("PGDATABASE", "postgres".into()),
                ("PGHOST", "127.0.0.1".into()),
                ("PGPORT", port.to_string()),
                ("PGUSER", "postgres".into()),
            ],
            Self::Redis => vec![self.endpoint(port)],
            Self::CockroachDb => vec![
                ("COCKROACH_HOST", format!("127.0.0.1:{port}")),
                self.endpoint(port),
                ("CRDB_HTTP_PORT", r("http").to_string()),
            ],
            Self::Nats => vec![
                self.endpoint(port),
                ("NATS_MONITOR_PORT", r("monitor").to_string()),
                ("NATS_MONITORING_URL", format!("http://127.0.0.1:{}", r("monitor"))),
            ],
            Self::SpiceDb => vec![
                self.endpoint(port),
                ("SPICEDB_HTTP_PORT", r("http").to_string()),
                ("SPICEDB_METRICS_PORT", r("metrics").to_string()),
                ("SPICEDB_PRESHARED_KEY", SPICEDB_KEY.into()),
            ],
        }
    }
}

/// The cluster locale is fixed at initdb. Make it independent of the invoking shell.
/// Redis also needs a locale available on minimal hosts. Project `[env]` still wins.
pub fn preset_env(preset: Option<&str>) -> &'static [(&'static str, &'static str)] {
    match preset.and_then(Preset::find) {
        Some(Preset::Postgres) => &[("LC_ALL", POSTGRES_LOCALE)],
        Some(Preset::Redis) => &[("LC_ALL", "C")],
        _ => &[],
    }
}

/// The locale a new Postgres cluster is initialized with (see [`preset_env`]).
pub const POSTGRES_LOCALE: &str = "C.UTF-8";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reserved_role_is_exported_on_the_assigned_port() {
        for preset in Preset::ALL {
            assert_eq!(Preset::find(preset.name()), Some(preset));
            let reservations = IndexMap::from_iter(preset.roles().iter().enumerate()
                .map(|(i, (role, _))| (format!("svc.{role}"), 24200 + i as u16)));
            let secondary = preset.ports("svc", &reservations);
            let exports = preset.exports(24100, &secondary);
            for port in reservations.values() {
                assert!(exports.iter().any(|(_, value)| *value == port.to_string()), "{preset:?} {exports:?}");
            }
        }
    }

    #[test]
    fn postgres_gets_a_utf8_locale_and_redis_one_every_system_has() {
        assert_eq!(preset_env(Some("postgres")), &[("LC_ALL", "C.UTF-8")]);
        assert_eq!(preset_env(Some("redis")), &[("LC_ALL", "C")]);
        for other in [None, Some("nats"), Some("cockroachdb"), Some("spicedb")] {
            assert!(preset_env(other).is_empty(), "{other:?}");
        }
    }
}
