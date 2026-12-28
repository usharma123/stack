//! Ports that no two tests of a user are given at once, whatever binary or worktree they run in.

use serde_json::Value;
use stack::ports::{assign, Request};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// [`FixturePorts::free`], claimed until this process ends.
#[allow(dead_code)]
pub fn free_port() -> u16 {
    static CLAIMED: FixturePorts = FixturePorts(Mutex::new(BTreeMap::new()));
    CLAIMED.free()
}

/// Separate state directories share one host. All test binaries of a user share
/// lock files, whatever worktree or Cargo output directory they come from. Keep the guards through the last restart, including secondary ports.
#[derive(Default)]
pub struct FixturePorts(Mutex<BTreeMap<u16, stack::state::FileLock>>);

#[allow(dead_code)]
impl FixturePorts {
    /// A port nothing listens on, assigned as Stack assigns one, and claimed.
    pub fn free(&self) -> u16 {
        loop {
            let (dir, claim) = (tempfile::tempdir().unwrap(), FixturePorts::default());
            let request = Request { service: "free".into(), fixed: None };
            let port = assign(dir.path(), dir.path(), &[request], false, |_| false).unwrap()["free"];
            if claim.hold([port]).is_ok() {
                self.0.lock().unwrap().append(&mut claim.0.into_inner().unwrap());
                return port;
            }
        }
    }

    /// Claim the whole set or return the contended port and drop all new locks.
    pub fn hold(&self, ports: impl IntoIterator<Item = u16>) -> Result<(), u16> {
        let mut held = self.0.lock().unwrap();
        let mut pending = BTreeMap::new();
        for port in ports {
            if held.contains_key(&port) {
                continue;
            }
            let path = PathBuf::from(format!("/tmp/stack-fixture-ports-{}/{port}", unsafe { libc::getuid() }));
            let Some(lock) = stack::state::FileLock::try_acquire(&path).unwrap() else { return Err(port) };
            pending.insert(port, lock);
        }
        held.append(&mut pending);
        Ok(())
    }

    /// Resolve contention during setup only. `compile --reassign-ports` moves
    /// unrelated ports and can alternate between two occupied candidates.
    /// Instead, temporarily pin every blocked number in this checkout's private
    /// registry. The allocator moves only the displaced services. The next plain
    /// compile drops the temporary pins and reports the real assignments.
    pub fn compile(&self, state: &Path, run: impl Fn() -> Value) -> Value {
        let mut blocked = std::collections::BTreeSet::new();
        loop {
            let data = run();
            let primary = data["ports"].as_object().unwrap_or_else(|| panic!("missing fixture ports: {data}"));
            let secondary = data["secondary_ports"].as_object().into_iter().flatten();
            let ports = primary.iter().chain(secondary);
            let Err(port) = self.hold(ports.clone().map(|(_, p)| u16::try_from(p.as_u64().unwrap()).unwrap())) else {
                return data;
            };
            assert!(blocked.insert(port), "fixture port {port} was assigned again");
            let project = Path::new(data["output"].as_str().unwrap()).parent().unwrap();
            let mut requests: Vec<_> = ports.map(|(name, value)| {
                let fixed = data["stack"]["services"][name]["value"]["port"].as_u64().map(|p| u16::try_from(p).unwrap());
                assert_ne!(fixed, Some(port), "fixture pins {name} to port {value} held by another fixture");
                Request { service: name.clone(), fixed }
            }).collect();
            requests.extend(blocked.iter().map(|&p| Request { service: format!("blocked/{p}"), fixed: Some(p) }));
            assign(state, project, &requests, false, |_| false).unwrap();
        }
    }
}
