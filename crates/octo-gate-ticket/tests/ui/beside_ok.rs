use core::future::Future;

use octo_gate_ticket::{GatedMutex, RootSignal, Unlocked};

struct GateKey;

struct Locks {
    placement: GatedMutex<()>,
}

fn pair_futures<A: Future, B: Future>(_a: A, _b: B) {}

async fn ok(unlocked: &mut Unlocked<Locks, GateKey>, sig: &mut RootSignal<u32>) {
    let (run_unlocked, beside) = unlocked.beside();
    let run_fut = async move {
        let _guard = run_unlocked.placement.lock_owned(run_unlocked.loan()).await;
    };
    let watch_fut = sig.changed_beside(&beside);
    pair_futures(run_fut, watch_fut);
}

fn main() {
    let _ = ok;
}
