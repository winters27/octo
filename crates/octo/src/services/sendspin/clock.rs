//! Sendspin's time filter (spec 9.1): a two-dimensional Kalman filter over the offset between
//! the server's clock and this one, and its drift. A source stamps each chunk with the server
//! time that maps to the moment it was captured here.

const PROCESS_STD_DEV: f64 = 0.0;
const DRIFT_PROCESS_STD_DEV: f64 = 1e-11;
const FORGET_FACTOR: f64 = 2.0;
const ADAPTIVE_CUTOFF: f64 = 3.0;
const MIN_SAMPLES: u32 = 100;
const DRIFT_SIGNIFICANCE_THRESHOLD: f64 = 2.0;
const MAX_ERROR_SCALE: f64 = 0.5;

/// The filter's state, in microseconds.
#[derive(Debug, Clone)]
pub struct TimeFilter {
    offset: f64,
    drift: f64,
    p_oo: f64,
    p_od: f64,
    p_dd: f64,
    last_update: i64,
    count: u32,
    use_drift: bool,
}

impl Default for TimeFilter {
    fn default() -> Self {
        TimeFilter {
            offset: 0.0,
            drift: 0.0,
            p_oo: f64::INFINITY,
            p_od: 0.0,
            p_dd: 0.0,
            last_update: 0,
            count: 0,
            use_drift: false,
        }
    }
}

/// One `server/time` exchange: `T1` sent here, `T2` received there, `T3` sent there, `T4`
/// received here. `(measurement, max_error)`.
pub fn measure(t1: i64, t2: i64, t3: i64, t4: i64) -> (i64, i64) {
    let measurement = ((t2 - t1) + (t3 - t4)) / 2;
    let max_error = ((t4 - t1) - (t3 - t2)) / 2;
    (measurement, max_error)
}

impl TimeFilter {
    /// How many measurements it has taken in, up to `MIN_SAMPLES`.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// Takes one measurement observed at local time `time_added`.
    pub fn update(&mut self, measurement: i64, max_error: i64, time_added: i64) {
        if time_added <= self.last_update || max_error <= 0 {
            return;
        }
        let dt = (time_added - self.last_update) as f64;
        self.last_update = time_added;
        let measurement = measurement as f64;
        let r = (MAX_ERROR_SCALE * max_error as f64).powi(2);
        if self.count == 0 {
            self.offset = measurement;
            self.p_oo = r;
            self.drift = 0.0;
            self.count = 1;
            return;
        }
        if self.count == 1 {
            self.drift = (measurement - self.offset) / dt;
            self.p_dd = (self.p_oo + r) / (dt * dt);
            self.offset = measurement;
            self.p_oo = r;
            self.count = 2;
            return;
        }
        let offset_p = self.offset + self.drift * dt;
        let mut p_oo_p =
            self.p_oo + 2.0 * self.p_od * dt + self.p_dd * dt * dt + PROCESS_STD_DEV.powi(2) * dt;
        let mut p_od_p = self.p_od + self.p_dd * dt;
        let mut p_dd_p = self.p_dd + DRIFT_PROCESS_STD_DEV.powi(2) * dt;
        let y = measurement - offset_p;
        if self.count < MIN_SAMPLES {
            self.count += 1;
        } else if y.abs() > ADAPTIVE_CUTOFF * max_error as f64 {
            let forget = FORGET_FACTOR * FORGET_FACTOR;
            p_oo_p *= forget;
            p_od_p *= forget;
            p_dd_p *= forget;
        }
        let s = p_oo_p + r;
        let k_o = p_oo_p / s;
        let k_d = p_od_p / s;
        self.offset = offset_p + k_o * y;
        self.drift += k_d * y;
        self.p_oo = p_oo_p - k_o * p_oo_p;
        self.p_od = p_od_p - k_d * p_oo_p;
        self.p_dd = p_dd_p - k_d * p_od_p;
        self.use_drift = self.drift * self.drift > DRIFT_SIGNIFICANCE_THRESHOLD.powi(2) * self.p_dd;
    }

    fn d(&self) -> f64 {
        if self.use_drift { self.drift } else { 0.0 }
    }

    /// The server time for local time `t_client`.
    pub fn server_time(&self, t_client: i64) -> i64 {
        let d = self.d();
        t_client + round_away(self.offset + d * (t_client - self.last_update) as f64)
    }

    /// The local time for server time `t_server`.
    pub fn client_time(&self, t_server: i64) -> i64 {
        let d = self.d();
        round_away((t_server as f64 - self.offset + d * self.last_update as f64) / (1.0 + d))
    }
}

/// Rounds to the nearest integer, halves away from zero (`f64::round` does exactly this).
fn round_away(value: f64) -> i64 {
    value.round() as i64
}

/// The best measurement of a burst: the lowest `max_error` above 0, as `(measurement,
/// max_error, time_added)`.
pub fn best_of(burst: &[(i64, i64, i64)]) -> Option<(i64, i64, i64)> {
    burst
        .iter()
        .copied()
        .filter(|(_, max_error, _)| *max_error > 0)
        .min_by_key(|(_, max_error, _)| *max_error)
}
