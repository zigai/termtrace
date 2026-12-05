use std::time::Duration;

const DELAYS: [Duration; 4] = [
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(5),
    Duration::from_millis(10),
];

// Short first waits catch quick transitions; later waits settle at the longest delay.
#[derive(Debug)]
pub(crate) struct Backoff {
    attempt: usize,
}

impl Backoff {
    pub(crate) const fn new() -> Self {
        return Self { attempt: 0 };
    }

    pub(crate) fn next_delay(&mut self) -> Duration {
        let delay = DELAYS
            .get(self.attempt)
            .copied()
            .unwrap_or(Duration::from_millis(10));

        self.attempt = self.attempt.saturating_add(1);
        return delay;
    }
}
