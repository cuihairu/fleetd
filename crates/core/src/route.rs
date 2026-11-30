//! Route resolution (IROH-001): pure decision face for "how do we reach a
//! host" — `local | direct | relay | down`.
//!
//! Facts in: whether the host's agent heartbeat was seen, what infra-watch
//! reports, and the per-worker transport channel override. Decision table
//! (docs/design/iroh-transport.md §2 — fleetd keeps the routing brain, iroh
//! only carries bytes):
//!
//! | dst == self            | → local  (no network face involved)          |
//! | channel = off          | → down   (config explicitly forbids)         |
//! | channel = direct/relay | → forced to that transport when reachable |
//! | !agent_seen            | → down   (never saw the agent: undeliverable)|
//! | agent_seen + watch up  | → direct (QUIC hole-punch works LAN/NET)     |
//! | agent_seen + watch down| → relay  (direct path presumed blocked)      |
//!
//! Hysteresis: a `direct ↔ relay` flip only lands once the new state has
//! held for [`ROUTE_HYSTERESIS_SECS`] (5 min) since the last flip, so a
//! flapping infra-watch cannot bounce traffic. `local` and `down` are facts,
//! not signals — they apply immediately.

/// How long a direct↔relay change must hold before it lands (5 min).
pub const ROUTE_HYSTERESIS_SECS: i64 = 300;

/// The transport chosen for reaching one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Execute on this machine, no transport.
    Local,
    /// iroh QUIC direct connection (hole-punched or LAN).
    Direct,
    /// iroh via relay (direct path presumed blocked).
    Relay,
    /// Undeliverable: agent unseen or transport forbidden.
    Down,
}

impl Route {
    pub fn as_str(&self) -> &'static str {
        match self {
            Route::Local => "local",
            Route::Direct => "direct",
            Route::Relay => "relay",
            Route::Down => "down",
        }
    }
}

/// Per-worker transport channel configuration (workers.channel face).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// No override: decide from the observed facts.
    Auto,
    /// Config forces the direct transport.
    Direct,
    /// Config forces the relay transport.
    Relay,
    /// Config forbids transport to this host entirely.
    Off,
}

impl Channel {
    /// Parse a `workers.channel` value; unknown strings fall back to Auto
    /// (config typos must not take the whole fleet down).
    pub fn parse(s: &str) -> Channel {
        match s.trim().to_ascii_lowercase().as_str() {
            "direct" => Channel::Direct,
            "relay" => Channel::Relay,
            "off" => Channel::Off,
            _ => Channel::Auto,
        }
    }
}

/// All facts the decision reads. Kept a plain struct so callers can build it
/// from ledger rows / infra-watch snapshots without touching this module.
#[derive(Debug, Clone)]
pub struct RouteInput<'a> {
    /// Target host name.
    pub dst_host: &'a str,
    /// This machine's own host name.
    pub self_host: &'a str,
    /// The target's agent heartbeat was seen inside the freshness window.
    pub agent_seen: bool,
    /// infra-watch currently reports the target machine up.
    pub infra_watch: bool,
    /// The configured transport channel for this worker.
    pub channel: Channel,
    /// Current time (unix secs).
    pub now: i64,
    /// Last route decision (for hysteresis; None = cold start).
    pub last_route: Option<Route>,
    /// When the last non-local decision flip landed (None = cold start).
    pub last_flip: Option<i64>,
}

impl<'a> RouteInput<'a> {
    /// Convenience constructor: facts only, no hysteresis state.
    pub fn new(dst_host: &'a str, self_host: &'a str, agent_seen: bool, infra_watch: bool) -> Self {
        RouteInput {
            dst_host,
            self_host,
            agent_seen,
            infra_watch,
            channel: Channel::Auto,
            now: 0,
            last_route: None,
            last_flip: None,
        }
    }
}

/// Resolve the route to `input.dst_host`. Deterministic: the same input
/// always yields the same decision (no clocks besides the passed `now`).
pub fn resolve(input: &RouteInput) -> Route {
    // Local execution never touches a transport.
    if input.dst_host == input.self_host {
        return Route::Local;
    }
    // Config forbids this host entirely.
    if input.channel == Channel::Off {
        return Route::Down;
    }
    // Facts: no agent heartbeat = nothing to talk to.
    if !input.agent_seen {
        return Route::Down;
    }
    // Reachable: pick the transport (config override wins over facts).
    let fresh = match input.channel {
        Channel::Direct => Route::Direct,
        Channel::Relay => Route::Relay,
        Channel::Off | Channel::Auto => {
            if input.infra_watch {
                Route::Direct
            } else {
                Route::Relay
            }
        }
    };
    // Hysteresis: only direct↔relay flips are damped; a forced channel is
    // an operator decision and lands immediately.
    if let (Some(last), Some(flip)) = (input.last_route, input.last_flip) {
        if matches!(last, Route::Direct | Route::Relay)
            && matches!(fresh, Route::Direct | Route::Relay)
            && last != fresh
            && input.channel == Channel::Auto
            && input.now - flip < ROUTE_HYSTERESIS_SECS
        {
            return last;
        }
    }
    fresh
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(up: bool) -> RouteInput<'static> {
        RouteInput::new("work-runner", "flagship", true, up)
    }

    #[test]
    fn self_is_always_local() {
        let inp = RouteInput::new("flagship", "flagship", false, false);
        assert_eq!(resolve(&inp), Route::Local);
        let inp = RouteInput::new("flagship", "flagship", true, true);
        assert_eq!(resolve(&inp), Route::Local);
    }

    #[test]
    fn unseen_agent_means_down() {
        let mut inp = RouteInput::new("work-runner", "flagship", false, true);
        assert_eq!(resolve(&inp), Route::Down);
        inp.agent_seen = true;
        assert_eq!(resolve(&inp), Route::Direct);
    }

    #[test]
    fn facts_choose_direct_or_relay() {
        assert_eq!(resolve(&seen(true)), Route::Direct);
        assert_eq!(resolve(&seen(false)), Route::Relay);
    }

    #[test]
    fn channel_config_forces_transport() {
        let mut inp = seen(false); // watch down: facts would say relay
        inp.channel = Channel::Direct;
        assert_eq!(resolve(&inp), Route::Direct);
        let mut inp = seen(true); // watch up: facts would say direct
        inp.channel = Channel::Relay;
        assert_eq!(resolve(&inp), Route::Relay);
    }

    #[test]
    fn channel_off_is_down_even_when_alive() {
        let mut inp = seen(true);
        inp.channel = Channel::Off;
        assert_eq!(resolve(&inp), Route::Down);
    }

    #[test]
    fn degrade_to_relay_respects_hysteresis() {
        let mut inp = seen(true);
        inp.now = 1000;
        assert_eq!(resolve(&inp), Route::Direct);
        // Watch drops at t=1200: within the 5 min window, hold direct.
        inp.infra_watch = false;
        inp.now = 1200;
        inp.last_route = Some(Route::Direct);
        inp.last_flip = Some(1000);
        assert_eq!(resolve(&inp), Route::Direct);
        // After the window the degrade lands.
        inp.now = 1000 + ROUTE_HYSTERESIS_SECS;
        assert_eq!(resolve(&inp), Route::Relay);
    }

    #[test]
    fn recovery_to_direct_is_damped_too() {
        let mut inp = seen(false); // facts: relay
        inp.now = 4000;
        inp.last_route = Some(Route::Relay);
        inp.last_flip = Some(3800);
        assert_eq!(resolve(&inp), Route::Relay);
        // Watch comes back 200s into the window: hold relay.
        inp.infra_watch = true;
        inp.now = 4000;
        assert_eq!(resolve(&inp), Route::Relay);
        // Past the window: flip to direct.
        inp.now = 3800 + ROUTE_HYSTERESIS_SECS + 1;
        assert_eq!(resolve(&inp), Route::Direct);
    }

    #[test]
    fn down_and_local_apply_immediately_without_hysteresis() {
        // Agent dies mid-window: down is a fact, no damping.
        let mut inp = seen(true);
        inp.now = 5000;
        inp.last_route = Some(Route::Direct);
        inp.last_flip = Some(4900);
        inp.agent_seen = false;
        assert_eq!(resolve(&inp), Route::Down);
        // Forcing a channel bypasses hysteresis (operator decision).
        let mut inp = seen(false);
        inp.now = 5000;
        inp.last_route = Some(Route::Relay);
        inp.last_flip = Some(4900);
        inp.channel = Channel::Direct;
        assert_eq!(resolve(&inp), Route::Direct);
    }

    #[test]
    fn deterministic_for_same_input() {
        let mut inp = seen(true);
        inp.now = 42;
        inp.last_route = Some(Route::Relay);
        inp.last_flip = Some(10);
        let a = resolve(&inp);
        let b = resolve(&inp);
        assert_eq!(a, b);
        assert_eq!(Route::Local.as_str(), "local");
        assert_eq!(Route::Direct.as_str(), "direct");
        assert_eq!(Route::Relay.as_str(), "relay");
        assert_eq!(Route::Down.as_str(), "down");
    }

    #[test]
    fn channel_parse_is_lenient() {
        assert_eq!(Channel::parse("direct"), Channel::Direct);
        assert_eq!(Channel::parse(" Relay "), Channel::Relay);
        assert_eq!(Channel::parse("off"), Channel::Off);
        assert_eq!(Channel::parse("garbage"), Channel::Auto);
    }
}
