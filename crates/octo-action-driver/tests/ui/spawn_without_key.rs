use octo_action_driver::DriverKey;
use octo_gate_ticket::DriverThread;

fn main() {
    let drivers = DriverThread::<DriverKey>::start().unwrap();
    let key = DriverKey { _sealed: () };
    let _handle = drivers.spawn(&key, async {});
}
