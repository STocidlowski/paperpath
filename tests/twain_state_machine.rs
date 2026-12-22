//! The TWAIN state machine, driven through the fake DSM.
//!
//! The numbered states are a documentation device; what is testable is which
//! transitions are legal. Two layers are checked: the pure transition table, and
//! the `Session` that refuses an illegal call *before* sending it — so a driver
//! is never blamed for a mistake this crate made.

// The TWAIN module only exists on 64-bit targets.
#![cfg(target_pointer_width = "64")]

//! Integration test, so the package's `[lints]` block applies to it as well.
//! `unwrap_used`/`expect_used`/`panic` are denied there and stay denied in
//! `src/`; a test that fails should say which assertion failed, and `unwrap` on
//! a fixture is the clearest way to say it, so they are allowed here rather than
//! the crate's lints being loosened.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]


use paperpath::twain::dsm::{
    DsmEntry, FakeDsm, Item, Session, State, Triplet, is_teardown, legal_transition,
    transition_of,
};
use paperpath::twain::{TwainError, cap, dat, dg, msg};

const OPENDSM: Triplet = Triplet::new(dg::CONTROL, dat::PARENT, msg::OPENDSM);
const OPENDS: Triplet = Triplet::new(dg::CONTROL, dat::IDENTITY, msg::OPENDS);
const ENABLEDS: Triplet = Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::ENABLEDS);
const DISABLEDS: Triplet = Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::DISABLEDS);
const CLOSEDS: Triplet = Triplet::new(dg::CONTROL, dat::IDENTITY, msg::CLOSEDS);
const CLOSEDSM: Triplet = Triplet::new(dg::CONTROL, dat::PARENT, msg::CLOSEDSM);
const ENDXFER: Triplet = Triplet::new(dg::CONTROL, dat::PENDINGXFERS, msg::ENDXFER);
const RESET_PENDING: Triplet = Triplet::new(dg::CONTROL, dat::PENDINGXFERS, msg::RESET);

#[test]
fn the_ladder_advances_one_step_at_a_time() {
    assert!(legal_transition(State::Null, State::DsmLoaded));
    assert!(legal_transition(State::DsmLoaded, State::DsmOpen));
    assert!(legal_transition(State::DsmOpen, State::SourceOpen));
    assert!(legal_transition(State::SourceOpen, State::SourceEnabled));
    assert!(legal_transition(State::SourceEnabled, State::Transferring));
    assert_eq!(State::Transferring.number(), 7);
    assert_eq!(State::Null.number(), 1);
}

#[test]
fn illegal_transitions_are_rejected_by_the_table() {
    // Skipping the DSM open, or opening a source before the DSM, or transferring
    // from a state where nothing is enabled.
    assert!(!legal_transition(State::Null, State::SourceOpen));
    assert!(!legal_transition(State::DsmLoaded, State::SourceOpen));
    assert!(!legal_transition(State::DsmOpen, State::SourceEnabled));
    assert!(!legal_transition(State::SourceOpen, State::Transferring));
    assert!(!legal_transition(State::Null, State::Transferring));
    // Closing the DSM from a state where a source is still open is not a legal
    // single step either — the source has to go first.
    assert!(!legal_transition(State::SourceOpen, State::DsmLoaded));
    // Staying put is not a transition.
    assert!(!legal_transition(State::DsmOpen, State::DsmOpen));
}

#[test]
fn a_session_refuses_an_illegal_call_before_sending_it() {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    let mut session = Session::new(dsm);

    // Capability negotiation from state 2 (DSM loaded, not opened).
    let error = session.get_capability(cap::XRESOLUTION);
    assert!(
        matches!(error, Err(TwainError::Protocol { .. })),
        "a capability read from state 2 must be this crate's own protocol error, got {error:?}"
    );
    // The point of checking first: the call never reached the DSM at all, so a
    // driver cannot be blamed for it.
    assert!(
        session_calls_none_of(&session, dat::CAPABILITY),
        "an illegal call must not be sent"
    );
}

#[test]
fn enumeration_before_opening_the_dsm_is_refused() {
    let mut session = Session::new(FakeDsm::new());
    assert!(matches!(
        session.enumerate(),
        Err(TwainError::Protocol { .. })
    ));
}

#[test]
fn the_happy_path_walks_the_ladder() {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    let mut session = Session::new(dsm);
    assert_eq!(session.state(), State::DsmLoaded);

    session.open_dsm(0x1234).expect("open dsm");
    assert_eq!(session.state(), State::DsmOpen);

    let sources = session.enumerate().expect("enumerate");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].product_name, "Epson ES-400");

    session.open_source(0, &sources[0]).expect("open source");
    assert_eq!(session.state(), State::SourceOpen);
    assert_eq!(session.open_index(), Some(0));
}

#[test]
fn the_fake_dsm_enforces_the_ladder_itself() {
    // The fake is not a yes-machine: a client that sends MSG_ENABLEDS from state
    // 3 gets TWCC_SEQERROR, the way a real DSM would. That is what makes it
    // usable as a check on the client rather than a mirror of it.
    let mut dsm = FakeDsm::new();
    dsm.force_state(State::DsmOpen);
    let (reply, _) = dsm.exchange(ENABLEDS, Item::None);
    assert_eq!(reply.rc, paperpath::twain::rc::FAILURE);
    assert_eq!(reply.cc, paperpath::twain::cc::SEQERROR);
}

#[test]
fn a_driver_failure_becomes_the_mapped_error_not_a_panic() {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    let mut session = Session::new(dsm);
    dsm_fail(&mut session, OPENDSM, paperpath::twain::rc::FAILURE, paperpath::twain::cc::NODS);
    assert_eq!(session.open_dsm(0), Err(TwainError::DeviceOffline));
}

#[test]
fn the_five_teardown_ops_are_exactly_the_state_reducing_five() {
    // From the spec's TWCC_CHECKDEVICEONLINE exception list: these are the only
    // operations that must work when the device is offline, so they are the only
    // ones teardown may send.
    assert!(is_teardown(ENDXFER));
    assert!(is_teardown(RESET_PENDING));
    assert!(is_teardown(DISABLEDS));
    assert!(is_teardown(CLOSEDS));
    assert!(is_teardown(CLOSEDSM));
    // And these are not.
    assert!(!is_teardown(OPENDSM));
    assert!(!is_teardown(OPENDS));
    assert!(!is_teardown(ENABLEDS));
    assert!(!is_teardown(Triplet::new(dg::CONTROL, dat::STATUS, msg::GET)));
    assert!(!is_teardown(Triplet::new(dg::IMAGE, dat::IMAGENATIVEXFER, msg::GET)));
}

#[test]
fn teardown_runs_all_five_in_order_even_when_every_one_fails() {
    // The crash-on-close driver, minus the crash: a source that refuses every
    // teardown call must still be walked through all five, and the caller must
    // get no error — a page that already transferred is worth more than a clean
    // close, and a teardown failure is never the operator's problem.
    let mut dsm = FakeDsm::new();
    dsm.fail_teardown = true;
    let mut session = Session::new(dsm);
    session.teardown();

    let sent: Vec<Triplet> = session_calls(&session);
    let teardown_sent: Vec<Triplet> = sent.iter().copied().filter(|triplet| is_teardown(*triplet)).collect();
    assert_eq!(
        teardown_sent,
        vec![ENDXFER, RESET_PENDING, DISABLEDS, CLOSEDS, CLOSEDSM],
        "all five, in reverse order of acquisition"
    );
}

#[test]
fn teardown_from_the_top_of_the_ladder_lands_back_at_state_2() {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    let mut session = Session::new(dsm);
    session.open_dsm(0).expect("open dsm");
    let sources = session.enumerate().expect("enumerate");
    session.open_source(0, &sources[0]).expect("open source");
    assert_eq!(session.state(), State::SourceOpen);

    session.teardown();
    assert_eq!(
        session.state(),
        State::DsmLoaded,
        "CLOSEDS then CLOSEDSM should leave the DSM loaded but closed"
    );
    assert_eq!(session.open_index(), None);
}

#[test]
fn teardown_is_attempted_from_a_state_the_table_would_refuse() {
    // The session's own legality check must not block teardown: if the client's
    // belief about the state is wrong (a driver closed things behind our back),
    // skipping CLOSEDS would leave the source open forever.
    let dsm = FakeDsm::new();
    let mut session = Session::new(dsm);
    assert_eq!(session.state(), State::DsmLoaded);
    session.teardown();
    let sent: Vec<Triplet> = session_calls(&session);
    assert!(
        sent.contains(&CLOSEDS),
        "CLOSEDS must be attempted whatever the state, got {sent:?}"
    );
    assert!(sent.contains(&CLOSEDSM));
}

#[test]
fn transition_of_names_the_state_each_op_reaches() {
    assert_eq!(transition_of(OPENDSM), Some(State::DsmOpen));
    assert_eq!(transition_of(OPENDS), Some(State::SourceOpen));
    assert_eq!(transition_of(ENABLEDS), Some(State::SourceEnabled));
    assert_eq!(transition_of(DISABLEDS), Some(State::SourceReady));
    assert_eq!(transition_of(CLOSEDS), Some(State::DsmOpen));
    assert_eq!(transition_of(CLOSEDSM), Some(State::DsmLoaded));
    assert_eq!(transition_of(ENDXFER), Some(State::SourceEnabled));
    assert_eq!(
        transition_of(Triplet::new(dg::CONTROL, dat::CAPABILITY, msg::GET)),
        None,
        "a capability read changes no state"
    );
}

#[test]
fn a_scripted_failure_lands_on_the_triplet_it_was_armed_for() {
    let mut dsm = FakeDsm::new();
    dsm.add_source("Epson ES-400");
    let mut session = Session::new(dsm);
    // Armed for OPENDS, so open_dsm must still succeed.
    dsm_fail(&mut session, OPENDS, paperpath::twain::rc::FAILURE, paperpath::twain::cc::NODS);
    session.open_dsm(0).expect("open_dsm must be unaffected");
    assert_eq!(session.state(), State::DsmOpen);
    let sources = session.enumerate().expect("enumerate");
    assert_eq!(
        session.open_source(0, &sources[0]),
        Err(TwainError::DeviceOffline)
    );
}

// --- helpers ---------------------------------------------------------------

/// Arm a one-shot failure on the fake a session owns.
fn dsm_fail(session: &mut Session<FakeDsm>, triplet: Triplet, rc: u16, cc: u16) {
    session.dsm_mut().fail_once(triplet, rc, cc);
}

fn session_calls(session: &Session<FakeDsm>) -> Vec<Triplet> {
    session.dsm().calls.clone()
}

fn session_calls_none_of(session: &Session<FakeDsm>, dat: u16) -> bool {
    !session_calls(session).iter().any(|call| call.dat == dat)
}
