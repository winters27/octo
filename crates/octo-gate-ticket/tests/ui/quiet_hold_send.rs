use octo_gate_ticket::DataMutex;
use octo_gate_ticket::quiet::{QuietHold, QuietLevel};

struct Key;

fn assert_send<T: Send>(_value: T) {}

fn bad_mutex_guard(mutex: &'static DataMutex<u32, Key>) {
    let guard = mutex.lock(&Key);
    assert_send(guard);
}

fn bad_quiet_hold() {
    let hold = QuietHold::new(QuietLevel::Guarded);
    assert_send(hold);
}

fn main() {
    let _ = (bad_mutex_guard, bad_quiet_hold);
}
