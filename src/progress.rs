//! Lifecycle progress as it happens. The lifecycle (`up`, `install`, `restart`) reports each
//! step to whatever [`Observer`] the calling thread installed, if any: the [`Terminal`] printer
//! for people, or the MCP server's progress notifier. Without an observer nothing is reported,
//! and results are unchanged either way.

use std::cell::RefCell;
use std::io::IsTerminal;
use std::rc::Rc;
use std::time::Instant;

/// Where a step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Started,
    Ok,
    Warning,
    Failed,
}

impl Phase {
    /// The status a result's `steps` records for the step (`started` is never recorded).
    pub fn status(self) -> &'static str {
        match self {
            Phase::Started => "started",
            Phase::Ok => "ok",
            Phase::Warning => "warning",
            Phase::Failed => "failed",
        }
    }
}

/// One step event. `code` is the error code of a failed step.
#[derive(Debug)]
pub struct Event<'a> {
    pub step: &'a str,
    pub phase: Phase,
    pub code: Option<&'a str>,
}

/// Called with each step event of the thread it is installed on.
pub type Observer = Rc<dyn Fn(&Event<'_>)>;

thread_local! {
    static CURRENT: RefCell<Option<Observer>> = const { RefCell::new(None) };
}

/// Restores the previous observer when dropped.
#[must_use = "progress is reported only while the scope is alive"]
pub struct Scope {
    previous: Option<Observer>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT.with(|c| *c.borrow_mut() = previous);
    }
}

/// Report this thread's lifecycle steps to `observer` (or to nobody, for `None`) while the
/// returned scope lives.
pub fn scope(observer: Option<Observer>) -> Scope {
    Scope { previous: CURRENT.with(|c| c.replace(observer)) }
}

/// Tell this thread's observer, if any, about `event`.
pub fn notify(event: Event<'_>) {
    let observer = CURRENT.with(|c| c.borrow().clone());
    if let Some(observer) = observer {
        observer(&event);
    }
}

/// A step is starting.
pub fn started(step: &str) {
    notify(Event { step, phase: Phase::Started, code: None });
}

/// Progress for people on stderr: one line when a step starts, one when it ends.
pub struct Terminal {
    color: bool,
    started: RefCell<Vec<(String, Instant)>>,
}

impl Terminal {
    /// A printer when stderr is a terminal; `None` otherwise (pipes and files stay clean).
    pub fn if_tty() -> Option<Observer> {
        let printer = std::io::stderr().is_terminal().then(|| Self::new(color_allowed()))?;
        Some(Rc::new(move |event| crate::diagnostics::bytes(format!("{}\n", printer.render(event)).into_bytes())))
    }

    pub fn new(color: bool) -> Self {
        Self { color, started: RefCell::new(Vec::new()) }
    }

    fn render(&self, event: &Event<'_>) -> String {
        let elapsed = {
            let mut started = self.started.borrow_mut();
            match event.phase {
                Phase::Started => {
                    started.push((event.step.to_string(), Instant::now()));
                    None
                }
                _ => started.iter().rposition(|(s, _)| s == event.step).map(|i| started.remove(i).1.elapsed()),
            }
        };
        let paint = |text: &str, code: &str| if self.color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() };
        let took = elapsed.map(|d| format!(" ({:.1}s)", d.as_secs_f64())).unwrap_or_default();
        match event.phase {
            Phase::Started => format!("stack: {} ...", event.step),
            Phase::Ok => format!("stack: {} {}{took}", event.step, paint("ok", "32")),
            Phase::Warning => format!("stack: {} {}{took}", event.step, paint("warning", "33")),
            Phase::Failed => {
                format!("stack: {} {}{took}{}", event.step, paint("FAIL", "31"), event.code.map(|c| format!(" [{c}]")).unwrap_or_default())
            }
        }
    }
}

/// Colour only on a terminal, and never when `NO_COLOR` is set to anything non-empty.
pub fn color_allowed() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()) && std::io::stderr().is_terminal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell as Cell;

    #[test]
    fn events_reach_the_installed_observer_until_its_scope_ends() {
        let seen = Rc::new(Cell::new(Vec::new()));
        {
            let seen = seen.clone();
            let _scope = scope(Some(Rc::new(move |e| seen.borrow_mut().push(format!("{}:{:?}", e.step, e.phase)))));
            started("install");
            notify(Event { step: "install", phase: Phase::Ok, code: None });
        }
        started("after");
        assert_eq!(*seen.borrow(), ["install:Started", "install:Ok"]);
    }

    #[test]
    fn an_observer_hears_steps_by_status_name_only_while_its_scope_lives() {
        let seen = Rc::new(Cell::new(Vec::new()));
        started("gc");
        {
            let seen = seen.clone();
            let _scope = scope(Some(Rc::new(move |e| seen.borrow_mut().push(format!("{} {}", e.step, e.phase.status())))));
            started("install");
            notify(Event { step: "install", phase: Phase::Failed, code: Some("store_failed") });
        }
        started("verify");
        assert_eq!(*seen.borrow(), ["install started", "install failed"]);
    }

    #[test]
    fn the_terminal_printer_marks_outcomes_without_colour_when_asked() {
        let t = Terminal::new(false);
        assert_eq!(t.render(&Event { step: "compile", phase: Phase::Started, code: None }), "stack: compile ...");
        let done = t.render(&Event { step: "compile", phase: Phase::Ok, code: None });
        assert!(done.starts_with("stack: compile ok ("), "{done}");
        let failed = t.render(&Event { step: "start", phase: Phase::Failed, code: Some("start_failed") });
        assert_eq!(failed, "stack: start FAIL [start_failed]");
        assert!(!failed.contains('\x1b'));
        let coloured = Terminal::new(true).render(&Event { step: "x", phase: Phase::Ok, code: None });
        assert!(coloured.contains("\x1b[32mok\x1b[0m"), "{coloured}");
    }
}
