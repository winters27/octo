mod gate {
    pub struct GateKey {
        _private: (),
    }
}

use octo_gate_ticket::{LockOnly, TicketCell, Unlocked, WakeTicket};

fn main() {
    let _u = Unlocked::new((), gate::GateKey { _private: () });
    let _l = LockOnly::new((), gate::GateKey { _private: () });
    let _t = WakeTicket::new(TicketCell::new(), None, gate::GateKey { _private: () });
}
