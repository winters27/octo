use octo_gate_ticket::{GatedRwLock, RootHandle, RootSignal, Unlocked};

struct GateKey;

struct Locks {
    write: GatedRwLock<()>,
}

async fn bad_signal(unlocked: &mut Unlocked<Locks, GateKey>, signal: &RootSignal<bool>) {
    let _share = unlocked.write.read_owned(unlocked.loan()).await;
    let _ = signal.wait_for(unlocked, |ready| *ready).await;
}

async fn bad_handle(unlocked: &mut Unlocked<Locks, GateKey>, handle: RootHandle<()>) {
    let _share = unlocked.write.read_owned(unlocked.loan()).await;
    let _ = handle.wait(unlocked).await;
}

fn main() {
    let _ = (bad_signal, bad_handle);
}
