//! What a preset's server always runs with, whichever runtime installed it.

/// Environment a preset's server (and so its one-time initialization) always gets, whatever the
/// caller's. The postgres preset runs a bare `initdb`, which takes the cluster's encoding and
/// collation from the locale it inherits: `SQL_ASCII` with collation `C` under `LC_ALL=C` or no
/// locale at all (CI, `env -i`, containers), `UTF8` in a UTF-8 shell, and fixed at the first
/// `up`. `C.UTF-8` gives every checkout a `UTF8` cluster with the same code-point collation on
/// macOS and Linux. Only a new cluster is affected: an existing one keeps the encoding and
/// collation it was created with, and `up` warns when it is not UTF8. A locale the project sets
/// in `[env]` reaches the server too and takes precedence (`[env]` is applied after this): that
/// is the project's committed choice, the same on every machine, not the caller's.
///
/// The redis preset's server takes its collation (for `SORT ... ALPHA`) from the inherited
/// locale and exits at once when that names a locale the machine lacks (`LANG=en_US.UTF-8` in a
/// minimal Linux image): `C`, which every system has, makes it start anywhere and sort the same
/// everywhere.
pub fn preset_env(preset: Option<&str>) -> &'static [(&'static str, &'static str)] {
    match preset {
        Some("postgres") => &[("LC_ALL", POSTGRES_LOCALE)],
        Some("redis") => &[("LC_ALL", "C")],
        _ => &[],
    }
}

/// The locale a new Postgres cluster is initialized with (see [`preset_env`]).
pub const POSTGRES_LOCALE: &str = "C.UTF-8";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_gets_a_utf8_locale_and_redis_one_every_system_has() {
        assert_eq!(preset_env(Some("postgres")), &[("LC_ALL", "C.UTF-8")]);
        assert_eq!(preset_env(Some("redis")), &[("LC_ALL", "C")]);
        for other in [None, Some("nats"), Some("cockroachdb"), Some("spicedb")] {
            assert!(preset_env(other).is_empty(), "{other:?}");
        }
    }
}
