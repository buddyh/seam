//! One place to run "put the system back" code when the process gets
//! SIGTERM, SIGINT or SIGHUP. A signal ends the process without unwinding, so
//! destructors never run. Channels that change system state (default audio
//! devices, virtual sinks) register a hook here. On a signal every hook runs,
//! one after the other, and then the process exits: 0 for SIGTERM (a clean
//! stop), 130 for SIGINT and 129 for SIGHUP. One handler for all, so two channels never
//! race to `exit` while the other is still restoring.

use std::sync::Mutex;

type Hook = Box<dyn Fn() + Send + Sync>;

static HOOKS: Mutex<Vec<Hook>> = Mutex::new(Vec::new());
/// True once the signal handler is installed. Stays false after a failed
/// install, so the next registration tries again.
static INSTALLED: Mutex<bool> = Mutex::new(false);

/// Registers `hook` and, the first time, installs the signal handler. Call
/// from inside the tokio runtime. A hook must be safe to run at any moment
/// and when there is nothing to restore.
pub fn on_signal(hook: impl Fn() + Send + Sync + 'static) {
    HOOKS.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(hook));
    let mut installed = INSTALLED.lock().unwrap_or_else(|e| e.into_inner());
    if *installed {
        return;
    }
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int), Ok(mut hup)) =
        (signal(SignalKind::terminate()), signal(SignalKind::interrupt()), signal(SignalKind::hangup()))
    else {
        tracing::warn!("shutdown: cannot install the signal handler; state is restored at the next start instead");
        return;
    };
    *installed = true;
    tokio::spawn(async move {
        let code = tokio::select! {
            // A clean stop: systemd and launchd count exit 0 as success.
            _ = term.recv() => 0,
            _ = int.recv() => 130,
            _ = hup.recv() => 129,
        };
        // Blocking `pactl` calls: keep them off the async workers.
        let _ = tokio::task::spawn_blocking(run_now).await;
        std::process::exit(code);
    });
}

/// Runs every hook, in registration order. A panicking hook does not stop
/// the others. For code that exits the process itself: call this first.
pub fn run_now() {
    let hooks = HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    for h in hooks.iter() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(h));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_hook_runs_in_order_even_after_a_panic() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let n = Arc::new(AtomicUsize::new(0));
        for i in 0..3 {
            let (order, n) = (order.clone(), n.clone());
            HOOKS.lock().unwrap().push(Box::new(move || {
                order.lock().unwrap().push(i);
                n.fetch_add(1, Ordering::Relaxed);
                if i == 1 {
                    panic!("hook failed");
                }
            }));
        }
        run_now();
        assert_eq!(*order.lock().unwrap(), vec![0, 1, 2]);
        assert_eq!(n.load(Ordering::Relaxed), 3);
    }
}
