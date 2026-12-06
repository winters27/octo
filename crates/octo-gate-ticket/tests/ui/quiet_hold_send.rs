use octo_gate_ticket::DataMutex;
use octo_gate_ticket::quiet::{QuietHold, QuietLevel};

struct Key;

fn bad_mutex_guard(mutex: &'static DataMutex<u32, Key>) {
    let guard = mutex.lock(&Key);
    let _ = std::thread::spawn(move || {
        let _ = *guard;
    });
}

fn bad_quiet_hold() {
    let hold = QuietHold::new(QuietLevel::Guarded);
    let _ = std::thread::spawn(move || {
        let _ = hold.level();
    });
}

fn main() {
    let _ = (bad_mutex_guard, bad_quiet_hold);
}
