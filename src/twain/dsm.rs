//! The DSM seam: one function pointer, two backends, and a state machine.
//!
//! ## Why there is a trait at all
//!
//! TWAIN is one C function. Everything — every capability read, every state
//! transition, every page — is a call through the single `DSM_Entry` pointer
//! resolved out of the DSM DLL. If that raw call were inlined into the client
//! logic, none of the logic could be tested without Windows, a DSM, and a
//! scanner, which is the situation [`crate`] exists to escape.
//!
//! So every client operation goes through [`DsmEntry`], which means exactly what
//! it says: *send a `(DG_, DAT_, MSG_)` triple with a payload, get a return code
//! back*. Two things implement it:
//!
//! * `native::WindowsDsm` (`#[cfg(windows)]`) — resolves `DSM_Entry` with
//!   `LoadLibraryExW`/`GetProcAddress` and calls it as `extern "system"`.
//!   **Not** `extern "C"`: on i686 the TWAIN header declares `PASCAL`
//!   (stdcall) and the callee pops its arguments, so a `C` declaration would
//!   corrupt the stack on 32-bit Windows. On `x86_64` the two are identical, which
//!   is exactly why the mistake survives until someone builds the 32-bit broker.
//! * [`FakeDsm`] — a TWAIN state machine in software, scriptable to return canned
//!   capability containers, arbitrary return and condition codes, and the
//!   stubborn-driver behaviours the failure catalogue names. This is what makes
//!   the protocol logic testable on Linux, and it is a deliverable, not a
//!   throwaway: a bug it can reproduce is a bug that can be fixed here instead of
//!   on a bench in a clinic.
//!
//! ## The state machine
//!
//! TWAIN's numbered states 1–7 are a documentation device; what is observable is
//! which of the four transitions — DSM opened, source opened, source enabled,
//! transfer running — has happened. [`State`] encodes the ladder and
//! [`legal_transition`] the allowed moves, so an illegal call is caught *before*
//! it is sent and reported as [`crate::twain::TwainError::Protocol`] rather than being
//! blamed on the driver.
//!
//! ## The five operations that must work when the device is offline
//!
//! `TWCC_CHECKDEVICEONLINE` is documented as possible "for any operation in state
//! 4 or higher, **except** ones that reduce state", and the exception list is
//! exactly five operations. Those five are the teardown path, and they are the
//! only ones guaranteed to be reachable when the hardware has gone:
//!
//! | # | Triplet | Effect |
//! |---|---|---|
//! | 1 | `DG_CONTROL / DAT_PENDINGXFERS / MSG_ENDXFER` | end a transfer |
//! | 2 | `DG_CONTROL / DAT_PENDINGXFERS / MSG_RESET` | abandon pending xfers |
//! | 3 | `DG_CONTROL / DAT_USERINTERFACE / MSG_DISABLEDS` | 6 → 5 |
//! | 4 | `DG_CONTROL / DAT_IDENTITY / MSG_CLOSEDS` | 5 → 3 |
//! | 5 | `DG_CONTROL / DAT_PARENT / MSG_CLOSEDSM` | 3 → 2 |
//!
//! [`Session::teardown`] runs them in that order and **swallows every failure**, logging
//! instead. A driver that faults in `MSG_CLOSEDS` must not lose a page that
//! already transferred, and a teardown error is never the operator's problem.

use std::collections::VecDeque;

use crate::twain::{
    CapContainer, SourceIdentity, TwValue, TwainCapabilities, TwainError, capability_name,
    classify, condition_name, container, modes_from_cap, resolutions_from_cap,
    synthesise_sources,
};

/// One TWAIN exchange: the triplet, plus the payload the driver reads or fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Triplet {
    /// `DG_*` — see [`crate::twain::dg`].
    pub dg: u32,
    /// `DAT_*` — see [`crate::twain::dat`].
    pub dat: u16,
    /// `MSG_*` — see [`crate::twain::msg`].
    pub msg: u16,
}

impl Triplet {
    /// Build a triplet.
    #[must_use]
    pub const fn new(dg: u32, dat: u16, msg: u16) -> Self {
        Self { dg, dat, msg }
    }
}

/// The five state-reducing operations that must succeed even when the device is
/// offline. See the table in the module docs.
#[must_use]
pub const fn is_teardown(triplet: Triplet) -> bool {
    let Triplet { dg, dat, msg } = triplet;
    let control = dg == crate::twain::dg::CONTROL;
    control
        && matches!(
            (dat, msg),
            (
                crate::twain::dat::PENDINGXFERS,
                crate::twain::msg::ENDXFER | crate::twain::msg::RESET
            ) | (crate::twain::dat::USERINTERFACE, crate::twain::msg::DISABLEDS)
                | (crate::twain::dat::IDENTITY, crate::twain::msg::CLOSEDS)
                | (crate::twain::dat::PARENT, crate::twain::msg::CLOSEDSM)
        )
}

/// The TWAIN state ladder.
///
/// The numbering is the spec's, but nothing here depends on the numbers being
/// contiguous — only on the ordering and on [`legal_transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    /// 1 — no DSM loaded.
    Null,
    /// 2 — the DSM DLL is loaded, `MSG_OPENDSM` not yet sent.
    DsmLoaded,
    /// 3 — the DSM is open. Sources can be enumerated and opened.
    DsmOpen,
    /// 4 — a source is open. Capability negotiation is legal from here.
    SourceOpen,
    /// 5 — the source's UI has been used, or it was enabled UI-only.
    SourceReady,
    /// 6 — the source is enabled and ready to transfer.
    SourceEnabled,
    /// 7 — a transfer is running.
    Transferring,
}

impl State {
    /// The spec's state number, for log and error text.
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Null => 1,
            Self::DsmLoaded => 2,
            Self::DsmOpen => 3,
            Self::SourceOpen => 4,
            Self::SourceReady => 5,
            Self::SourceEnabled => 6,
            Self::Transferring => 7,
        }
    }
}

/// Whether `from -> to` is a legal move on the ladder.
#[must_use]
pub fn legal_transition(from: State, to: State) -> bool {
    use State::{DsmLoaded, DsmOpen, Null, SourceEnabled, SourceOpen, SourceReady, Transferring};
    matches!(
        (from, to),
        (Null, DsmLoaded)
            | (DsmLoaded, DsmOpen)
            | (DsmOpen, DsmLoaded | SourceOpen)
            | (
                SourceOpen,
                DsmOpen | SourceReady | SourceEnabled
            )
            | (SourceReady, SourceOpen | SourceEnabled)
            | (SourceEnabled, SourceReady | Transferring)
            // A transfer is many strip-sized GETs, all taken in state 7, so
            // staying put is legal - without this the second strip of every
            // multi-strip page is refused by the fake's own state check.
            | (Transferring, Transferring | SourceEnabled)
    )
}

/// The state a triplet moves the session to, if it is a state-changing one.
#[must_use]
pub fn transition_of(triplet: Triplet) -> Option<State> {
    use crate::twain::{dat, dg, msg};
    let Triplet { dg, dat, msg } = triplet;
    if dg == dg::CONTROL {
        match (dat, msg) {
            // MSG_OPENDSM and MSG_CLOSEDS both land on state 3 - one climbing to
            // it, one falling back to it - so they share an arm.
            (dat::PARENT, msg::OPENDSM) | (dat::IDENTITY, msg::CLOSEDS) => {
                return Some(State::DsmOpen);
            }
            (dat::PARENT, msg::CLOSEDSM) => return Some(State::DsmLoaded),
            (dat::IDENTITY, msg::OPENDS) => return Some(State::SourceOpen),
            (
                dat::USERINTERFACE,
                msg::USERSELECT | msg::DISABLEDS,
            ) => return Some(State::SourceReady),
            (
                dat::USERINTERFACE,
                msg::ENABLEDS | msg::ENABLEDSUIONLY,
            ) => return Some(State::SourceEnabled),
            _ => {}
        }
    }
    if dg == dg::IMAGE && matches!(msg, msg::GET) {
        return Some(State::Transferring);
    }
    if dat == dat::PENDINGXFERS && msg == msg::ENDXFER {
        return Some(State::SourceEnabled);
    }
    None
}

/// The payload of one exchange.
///
/// Deliberately an enum over the handful of shapes this crate exchanges, rather
/// than a `*mut c_void`: that is what lets the fake be written in ordinary Rust.
/// The Windows backend lowers each arm to the corresponding `TW_*` struct.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Item {
    /// No payload (`MSG_OPENDSM` with a parent handle aside — see [`Item::Parent`]).
    #[default]
    None,
    /// `DAT_PARENT` — the parent window handle, zero when headless.
    Parent(u64),
    /// `DAT_IDENTITY` — filled in by an enumeration or consumed by `MSG_OPENDS`.
    Identity(SourceIdentity),
    /// `DAT_CAPABILITY` — the capability being read or written, and the container
    /// the driver filled in (read) or the one being written (set).
    Capability {
        /// The `CAP_*`/`ICAP_*` id.
        cap: u16,
        /// `None` for a read the driver must fill; `Some` for a `MSG_SET`.
        container: Option<CapContainer>,
    },
    /// `DAT_STATUS` — the condition code the driver left behind.
    Status(u16),
    /// `DAT_SETUPMEMXFER` — the buffer sizes the source wants. The three fields
    /// are zero on the way in and filled by the source.
    SetupMemXfer {
        /// `MinBufSize`
        min: u32,
        /// `MaxBufSize`
        max: u32,
        /// `Preferred` — the size this crate actually uses.
        preferred: u32,
    },
    /// `DAT_IMAGEMEMXFER` — one strip. `buffer`/`buffer_len` are what the caller
    /// owns; `bytes_written` is filled by the source and is the **only** length
    /// ever read out of the buffer.
    MemXfer(MemXfer),
    /// `DAT_IMAGEINFO` — the description of the image about to be transferred.
    ImageInfo(ImageInfo),
    /// `DAT_PENDINGXFERS` — how many images are still queued after an `ENDXFER`.
    PendingXfers {
        /// `Count`
        count: u16,
        /// `EOJ` — this was the last image of the job.
        end_of_job: bool,
    },
    /// `DAT_SETUPFILEXFER` — the file the source should write, and the `TWFF_*`
    /// format. The source may answer with a name of its own.
    SetupFileXfer {
        /// `FileName`
        filename: String,
        /// `Format`, a `TWFF_*`
        format: u16,
    },
    /// `DAT_USERINTERFACE` — whether to show the source's UI, and the parent
    /// window handle (`0` when headless).
    UserInterface {
        /// `ShowUI`
        show_ui: bool,
        /// `hParent`
        parent: u64,
    },
    /// `DAT_EVENT` — a window message offered to the source. Only meaningful on
    /// Windows with a real window; see
    /// `native::WindowsDsm`'s "Still unverified" list.
    Event {
        /// The message id, e.g. `WM_COMMAND`.
        message: u32,
        /// `wParam`, reinterpreted per message.
        word: u64,
        /// `lParam`, reinterpreted per message.
        long: i64,
    },
}

/// One `TW_IMAGEMEMXFER` strip, as Rust data.
///
/// `Copy` deliberately: the buffer is owned by [`crate::twain::transfer::StripBuffer`]
/// and this is only a description of it, so copying the description cannot
/// duplicate anything that matters.
#[derive(Clone, Copy, Debug)]
pub struct MemXfer {
    /// `Compression`, a `TWCP_*`.
    pub compression: u16,
    /// `BytesPerRow` for this block.
    pub bytes_per_row: u32,
    /// `Columns` in this block.
    pub columns: u32,
    /// `Rows` in this block.
    pub rows: u32,
    /// `XOffset`, pixels from the image's left edge.
    pub x_offset: u32,
    /// `YOffset`, rows from the image's top edge.
    pub y_offset: u32,
    /// `BytesWritten` — filled by the source.
    pub bytes_written: u32,
    /// Where the source writes. Owned by the caller, never by this value.
    pub buffer: *mut u8,
    /// How large that buffer is, so a wild `BytesWritten` can be refused.
    pub buffer_len: usize,
}

impl PartialEq for MemXfer {
    fn eq(&self, other: &Self) -> bool {
        self.compression == other.compression
            && self.bytes_per_row == other.bytes_per_row
            && self.columns == other.columns
            && self.rows == other.rows
            && self.x_offset == other.x_offset
            && self.y_offset == other.y_offset
            && self.bytes_written == other.bytes_written
            && self.buffer_len == other.buffer_len
    }
}

/// One `TW_IMAGEINFO`, as Rust data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageInfo {
    /// `XResolution`, dots per `ICAP_UNITS`.
    pub x_resolution: crate::twain::TwFix32,
    /// `YResolution`.
    pub y_resolution: crate::twain::TwFix32,
    /// `ImageWidth`, in pixels.
    pub image_width: i32,
    /// `ImageLength`, in rows.
    pub image_length: i32,
    /// `SamplesPerPixel`.
    pub samples_per_pixel: i16,
    /// `BitsPerPixel`, summed across samples.
    pub bits_per_pixel: i16,
    /// `Planar`.
    pub planar: bool,
    /// `PixelType`, a `TWPT_*`.
    pub pixel_type: i16,
    /// `Compression`, a `TWCP_*`.
    pub compression: u16,
}

/// The result of one exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    /// `TWRC_*`
    pub rc: u16,
    /// `TWCC_*`, as the driver left it. Read after every failure.
    pub cc: u16,
}

impl Reply {
    /// A clean success.
    #[must_use]
    pub const fn success() -> Self {
        Self {
            rc: crate::twain::rc::SUCCESS,
            cc: 0,
        }
    }

    /// Turn a reply into the error an operator should see, if it is an error.
    ///
    /// `TWRC_CHECKSTATUS` is *not* an error here: it means the driver applied
    /// something different from what was asked, and the caller's job is to read
    /// the value back, not to abort. The `bool` says whether that read-back is
    /// required.
    ///
    /// # Errors
    /// The variant [`crate::twain::classify`] maps this `(rc, cc)` pair onto, when that
    /// mapping is an error at all.
    pub fn error(&self) -> Result<bool, TwainError> {
        if self.rc == crate::twain::rc::CHECKSTATUS {
            return Ok(true);
        }
        match classify(self.rc, self.cc) {
            None => Ok(false),
            Some(error) => Err(error),
        }
    }
}

/// The seam. One exchange with the DSM.
///
/// Implementations must not mutate `state` — the [`Session`] owns the ladder and
/// checks legality before calling. `item` is taken by value and returned so both
/// backends can fill it without lifetimes leaking into the client logic.
pub trait DsmEntry {
    /// The payload a successful call produced.
    fn exchange(&mut self, triplet: Triplet, item: Item) -> (Reply, Item);

    /// The condition code the driver left after the last failure. TWAIN has no
    /// out-of-band error: the condition code is read with a *separate*
    /// `DAT_STATUS / MSG_GET`, which is itself a call.
    fn last_condition(&mut self) -> u16 {
        crate::twain::cc::BUMMER
    }

    /// Block until the enabled source reports `MSG_XFERREADY`.
    ///
    /// `MSG_ENABLEDS` returning is *not* readiness: the source says an image is
    /// waiting with a separate message, delivered through a callback or the
    /// host's message loop, and a transfer triplet sent before it arrives is a
    /// sequence error. The default answers "ready at once", which is what a
    /// scripted DSM is; the Windows backend pumps messages until the source
    /// says so.
    ///
    /// # Errors
    /// [`TwainError::Cancelled`] if the source asked to be closed instead, or
    /// [`TwainError::Driver`] on timeout.
    fn wait_transfer_ready(&mut self, timeout: std::time::Duration) -> Result<(), TwainError> {
        let _ = timeout;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The client logic, written against the trait
// ---------------------------------------------------------------------------

/// A TWAIN session: a DSM, a place on the state ladder, and the source currently
/// open.
///
/// This is where the protocol lives, and it compiles and is tested on every host
/// because it only knows [`DsmEntry`]. The public free functions in [`crate`]
/// build one over `native::WindowsDsm`; tests build one over [`FakeDsm`].
pub struct Session<S: DsmEntry> {
    dsm: S,
    state: State,
    open_index: Option<usize>,
    unit: crate::twain::TwUnit,
}

impl<S: DsmEntry> Session<S> {
    /// Wrap a DSM that has already been loaded (state 2).
    pub fn new(dsm: S) -> Self {
        Self {
            dsm,
            state: State::DsmLoaded,
            open_index: None,
            unit: crate::twain::TwUnit::Inches,
        }
    }

    /// The `ICAP_UNITS` the source settled on in the last
    /// [`Self::acquire_images`] — the unit every `TW_IMAGEINFO` resolution from
    /// that acquisition is expressed in. Inches until one has run.
    #[must_use]
    pub fn unit(&self) -> crate::twain::TwUnit {
        self.unit
    }

    /// The state the session believes it is in.
    #[must_use]
    pub fn state(&self) -> State {
        self.state
    }

    /// The DSM behind this session. Exposed so a test can script a failure or
    /// inspect which triplets were actually sent - the fake's whole purpose.
    pub fn dsm(&self) -> &S {
        &self.dsm
    }

    /// The DSM behind this session, mutably, for the same reason.
    pub fn dsm_mut(&mut self) -> &mut S {
        &mut self.dsm
    }

    /// Send one triplet, checking legality first and applying the transition
    /// only if the driver accepted it.
    ///
    /// Teardown triplets skip the legality check: they are the five operations
    /// that must be attempted unconditionally, and refusing to send one because
    /// the session believes it is in the wrong state would leave a source open.
    fn send(&mut self, triplet: Triplet, item: Item) -> Result<Item, TwainError> {
        if let Some(target) = transition_of(triplet)
            && !is_teardown(triplet)
            && !legal_transition(self.state, target)
        {
            return Err(TwainError::Protocol {
                detail: format!(
                    "{} -> {} is illegal from state {}",
                    self.state.number(),
                    target.number(),
                    self.state.number()
                ),
            });
        }

        let (mut reply, item) = self.dsm.exchange(triplet, item);
        if reply.rc == crate::twain::rc::FAILURE {
            // TWAIN has no error channel: the reason is a second call away.
            reply.cc = self.dsm.last_condition();
        }
        match reply.error() {
            Ok(_needs_readback) => {
                if let Some(target) = transition_of(triplet) {
                    self.state = target;
                }
                Ok(item)
            }
            Err(error) => Err(error),
        }
    }

    /// `MSG_OPENDSM`. Moves 2 → 3.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] if the session is not in state 2, or whatever the
    /// driver's reply maps to — see [`crate::twain::classify`].
    pub fn open_dsm(&mut self, parent: u64) -> Result<(), TwainError> {
        self.send(
            Triplet::new(crate::twain::dg::CONTROL, crate::twain::dat::PARENT, crate::twain::msg::OPENDSM),
            Item::Parent(parent),
        )
        .map(|_| ())
    }

    /// Walk `DAT_IDENTITY / MSG_GETFIRST|GETNEXT` to the end.
    ///
    /// `TWRC_ENDOFLIST` terminates the walk and is not an error. A source that
    /// does not claim `DG_IMAGE` is still returned — the caller decides whether
    /// to show it, because hiding it would make a misbehaving source invisible.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] when the DSM is not open, or the mapped failure for
    /// a reply the driver gave mid-walk.
    pub fn enumerate(&mut self) -> Result<Vec<SourceIdentity>, TwainError> {
        if self.state < State::DsmOpen {
            return Err(TwainError::Protocol {
                detail: format!("enumeration needs state 3, session is in {}", self.state.number()),
            });
        }
        let mut found = Vec::new();
        let mut triplet = Triplet::new(
            crate::twain::dg::CONTROL,
            crate::twain::dat::IDENTITY,
            crate::twain::msg::GETFIRST,
        );
        loop {
            let item = self.dsm.exchange(triplet, Item::Identity(SourceIdentity::default()));
            let (reply, item) = item;
            if reply.rc == crate::twain::rc::ENDOFLIST {
                break;
            }
            if reply.rc != crate::twain::rc::SUCCESS {
                return Err(classify(reply.rc, reply.cc).unwrap_or(TwainError::NoDevices));
            }
            match item {
                Item::Identity(identity) => found.push(identity),
                _ => {
                    return Err(TwainError::Protocol {
                        detail: "DAT_IDENTITY reply carried no identity".to_owned(),
                    });
                }
            }
            triplet = Triplet::new(crate::twain::dg::CONTROL, crate::twain::dat::IDENTITY, crate::twain::msg::GETNEXT);
        }
        Ok(found)
    }

    /// `MSG_OPENDS`. Moves 3 → 4.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] when the DSM is not open, or
    /// [`TwainError::DeviceOffline`]/[`TwainError::Busy`] per the driver's reply.
    pub fn open_source(&mut self, index: usize, identity: &SourceIdentity) -> Result<(), TwainError> {
        self.send(
            Triplet::new(crate::twain::dg::CONTROL, crate::twain::dat::IDENTITY, crate::twain::msg::OPENDS),
            Item::Identity(identity.clone()),
        )?;
        self.open_index = Some(index);
        Ok(())
    }

    /// Read one capability with `MSG_GET`.
    ///
    /// `MSG_GET` is chosen over `MSG_GETCURRENT` because the question a picker
    /// asks is "what may I choose", not "what is set now". Drivers are known to
    /// answer the two differently.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] when the source is not open (state below 4), or
    /// [`TwainError::SourceRejected`] when the driver does not implement the capability
    /// — `TWCC_CAPUNSUPPORTED`, or `TWCC_BADCAP` on a pre-1.7 source.
    pub fn get_capability(&mut self, cap: u16) -> Result<CapContainer, TwainError> {
        if self.state < State::SourceOpen {
            return Err(TwainError::Protocol {
                detail: format!(
                    "{} needs state 4, session is in {}",
                    capability_name(cap),
                    self.state.number()
                ),
            });
        }
        let item = self.send(
            Triplet::new(crate::twain::dg::CONTROL, crate::twain::dat::CAPABILITY, crate::twain::msg::GET),
            Item::Capability { cap, container: None },
        )?;
        match item {
            Item::Capability {
                container: Some(container),
                ..
            } => Ok(container),
            _ => Ok(CapContainer::Unknown),
        }
    }

    /// Read a capability and treat "the driver did not say" as `None`, so the
    /// caller's `unwrap_or` fallbacks are explicit rather than implicit.
    fn try_capability(&mut self, cap: u16) -> Option<CapContainer> {
        match self.get_capability(cap) {
            Ok(container) if container != CapContainer::Unknown => Some(container),
            Ok(_) => None,
            Err(error) => {
                // A missing capability is normal — old sources implement a
                // subset. Log it and let the caller fall back; do not fail the
                // whole capability read over one absent cap.
                log::debug!("CAP read failed: {error}");
                None
            }
        }
    }

    /// Write one capability, then **read it back**.
    ///
    /// `TWRC_CHECKSTATUS` means the driver is permitted by the protocol to have
    /// substituted a different value, and drivers do. So the read-back is not
    /// paranoia, it is the only way to know what the device will actually do.
    /// The returned value is what the source now reports, which may differ from
    /// what was written.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] when the source is not open, or the mapped failure for
    /// a refusal the driver actually reported. `TWRC_CHECKSTATUS` is **not** an error
    /// here — see [`Reply::error`].
    pub fn set_capability(
        &mut self,
        cap: u16,
        value: TwValue,
    ) -> Result<Option<TwValue>, TwainError> {
        let written = CapContainer::One(value);
        self.send(
            Triplet::new(crate::twain::dg::CONTROL, crate::twain::dat::CAPABILITY, crate::twain::msg::SET),
            Item::Capability {
                cap,
                container: Some(written),
            },
        )?;
        Ok(self
            .try_capability(cap)
            .and_then(|container| container.current().cloned()))
    }

    /// The capabilities that make a [`TwainCapabilities`].
    ///
    /// Every field degrades to "unknown" (empty / `0`) rather than failing: an
    /// empty list is the caller's documented signal to fall back, and a source
    /// that will not answer `ICAP_XRESOLUTION` is a source with an unknown
    /// resolution range, not a source that cannot scan.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] when the source is not open. Individual capability
    /// failures are absorbed into empty lists, not returned.
    pub fn capabilities(&mut self) -> Result<TwainCapabilities, TwainError> {
        if self.state < State::SourceOpen {
            return Err(TwainError::Protocol {
                detail: format!("capabilities need state 4, session is in {}", self.state.number()),
            });
        }

        // Units first, and set to inches before anything spatial is read. A
        // source that refuses the write is converted from whatever it reports
        // instead — assuming inches when it is in centimetres is a silent ×2.54.
        let unit = self.negotiate_units();

        let resolutions = self
            .try_capability(crate::twain::cap::XRESOLUTION)
            .map(|container| resolutions_from_cap(&container, unit))
            .unwrap_or_default();

        let optical_dpi = self
            .try_capability(crate::twain::cap::XNATIVERESOLUTION)
            .and_then(|container| {
                container
                    .current()
                    .and_then(TwValue::as_f64)
                    .and_then(|dpi| crate::twain::dpi_to_u32(crate::twain::dpi_from_per_unit(dpi, unit)))
            })
            .unwrap_or(0);

        let modes = self
            .try_capability(crate::twain::cap::PIXELTYPE)
            .map(|container| modes_from_cap(&container))
            .unwrap_or_default();

        let feeder_enabled = self
            .try_capability(crate::twain::cap::FEEDERENABLED)
            .and_then(|container| container.current().and_then(TwValue::as_bool))
            .unwrap_or(false);
        let duplex = self
            .try_capability(crate::twain::cap::DUPLEX)
            .and_then(|container| container.current().and_then(TwValue::as_bool))
            .unwrap_or(false);
        // `CAP_FEEDERLOADED` is `MSG_GET`-only and many sources refuse it; `None`
        // means "did not say", which suppresses `ADF Auto` rather than guessing.
        let feeder_loaded = self
            .try_capability(crate::twain::cap::FEEDERLOADED)
            .and_then(|container| container.current().and_then(TwValue::as_bool));

        Ok(TwainCapabilities {
            sources: synthesise_sources(feeder_enabled, feeder_loaded, duplex),
            modes,
            resolutions,
            optical_dpi,
        })
    }

    /// Ask the source to work in inches; fall back to whatever it reports.
    fn negotiate_units(&mut self) -> crate::twain::TwUnit {
        let asked = self.set_capability(
            crate::twain::cap::UNITS,
            TwValue::U32(u32::from(crate::twain::TwUnit::Inches.code())),
        );
        match asked {
            Ok(Some(TwValue::U32(code))) => crate::twain::TwUnit::from_code(u16::try_from(code).unwrap_or(0)),
            _ => self
                .try_capability(crate::twain::cap::UNITS)
                .and_then(|container| container.current().and_then(TwValue::as_u32))
                .map_or(crate::twain::TwUnit::Inches, |code| {
                    crate::twain::TwUnit::from_code(u16::try_from(code).unwrap_or(0))
                }),
        }
    }

    /// The five teardown operations, in order, each failure logged and dropped.
    ///
    /// Never propagates: a page that already transferred is worth more than a
    /// clean close, and these five are exactly the calls the spec says must work
    /// when nothing else does.
    pub fn teardown(&mut self) {
        use crate::twain::{dat, dg, msg};
        let steps = [
            Triplet::new(dg::CONTROL, dat::PENDINGXFERS, msg::ENDXFER),
            Triplet::new(dg::CONTROL, dat::PENDINGXFERS, msg::RESET),
            Triplet::new(dg::CONTROL, dat::USERINTERFACE, msg::DISABLEDS),
            Triplet::new(dg::CONTROL, dat::IDENTITY, msg::CLOSEDS),
            Triplet::new(dg::CONTROL, dat::PARENT, msg::CLOSEDSM),
        ];
        for step in steps {
            // Deliberately bypassing `send`: teardown must be attempted whatever
            // the session believes its state is, and its failure is logged, not
            // returned.
            let (reply, _) = self.dsm.exchange(step, Item::None);
            if reply.rc != crate::twain::rc::SUCCESS {
                log::debug!(
                    "teardown step (dg={:#06x} dat={:#06x} msg={:#06x}) -> rc={} cc={}",
                    step.dg,
                    step.dat,
                    step.msg,
                    crate::twain::return_name(reply.rc),
                    condition_name(reply.cc)
                );
            }
            if let Some(target) = transition_of(step) {
                self.state = target;
            }
        }
        self.open_index = None;
    }

    /// Which source index is open, if any.
    #[must_use]
    pub fn open_index(&self) -> Option<usize> {
        self.open_index
    }

    // -- transfer ----------------------------------------------------------

    /// `MSG_ENABLEDS` / `MSG_ENABLEDSUIONLY`. Moves 5 → 6.
    ///
    /// `parent` is the window handle the source may parent its UI to. **On
    /// Windows a real HWND is required for a source to show UI at all, and the
    /// source then sends messages that must be pumped** — the Windows backend
    /// supplies a hidden window when `parent` is 0. See the lists on
    /// `native::WindowsDsm`.
    ///
    /// # Errors
    /// [`TwainError::Protocol`] from an illegal state, or the mapped failure for
    /// a refusal the source reported.
    pub fn enable(&mut self, show_ui: bool, parent: u64) -> Result<(), TwainError> {
        // Always `MSG_ENABLEDS`; a headless acquire is `ShowUI = FALSE` on that
        // same message. `MSG_ENABLEDSUIONLY` is a different operation - it shows
        // the source's settings dialog and never transfers an image - and the
        // first version of this function sent it for the headless case.
        self.send(
            Triplet::new(
                crate::twain::dg::CONTROL,
                crate::twain::dat::USERINTERFACE,
                crate::twain::msg::ENABLEDS,
            ),
            Item::UserInterface { show_ui, parent },
        )
        .map(|_| ())
    }

    /// Wait for the enabled source to report `MSG_XFERREADY`.
    ///
    /// # Errors
    /// See [`DsmEntry::wait_transfer_ready`].
    pub fn wait_ready(&mut self, timeout: std::time::Duration) -> Result<(), TwainError> {
        self.dsm.wait_transfer_ready(timeout)
    }

    /// Write one capability for an acquisition and insist that it took.
    ///
    /// The read-back decides, not the return code: a driver may answer
    /// `TWRC_SUCCESS` and change nothing, or `TWRC_CHECKSTATUS` and substitute.
    fn require_capability(&mut self, cap: u16, value: TwValue) -> Result<(), TwainError> {
        let wanted = value.as_f64();
        let got = self.set_capability(cap, value)?;
        let matches = match (wanted, got.as_ref().and_then(TwValue::as_f64)) {
            (Some(wanted), Some(got)) => (wanted - got).abs() < 0.5,
            _ => false,
        };
        if matches {
            Ok(())
        } else {
            Err(TwainError::SourceRejected {
                cap: capability_name(cap).to_owned(),
                detail: format!("asked for {wanted:?}, the source now reports {got:?}"),
            })
        }
    }

    /// One whole acquisition on the open source: negotiate, enable without UI,
    /// wait for the source, transfer every pending image through memory, and
    /// disable.
    ///
    /// The request is applied capability by capability and each write is read
    /// back. `ICAP_XFERMECH` is mandatory (the transfer loop only speaks
    /// memory transfer); pixel type and resolution are mandatory when the
    /// request names them, because a page silently scanned at another
    /// resolution or depth is the wrong page. The paper-path switches are best
    /// effort, since a sheet-fed device has nothing to switch.
    ///
    /// # Errors
    /// [`TwainError::NotImplemented`] for a source that cannot run headless,
    /// [`TwainError::SourceRejected`] for a setting that did not take, and
    /// whatever the enable, wait and transfer steps report.
    pub fn acquire_images(
        &mut self,
        request: &crate::twain::TwainRequest,
        ready_timeout: std::time::Duration,
    ) -> Result<Vec<crate::twain::transfer::TransferredImage>, TwainError> {
        use crate::twain::abi;
        if self.state < State::SourceOpen {
            return Err(TwainError::Protocol {
                detail: format!("acquire needs state 4, session is in {}", self.state.number()),
            });
        }
        // A source that will not run without its own dialog is not driven
        // headless: asking it anyway is how a scan hangs a thread.
        if !self
            .try_capability(crate::twain::cap::UICONTROLLABLE)
            .and_then(|container| container.current().and_then(TwValue::as_bool))
            .unwrap_or(false)
        {
            return Err(TwainError::NotImplemented {
                detail: "this source cannot acquire with its dialog hidden".to_owned(),
            });
        }

        let unit = self.negotiate_units();
        self.unit = unit;
        self.require_capability(abi::ICAP_XFERMECH, TwValue::U32(u32::from(abi::TWSX_MEMORY)))?;

        let source = request.source.to_ascii_lowercase();
        if !source.is_empty() {
            let feeder = source.contains("adf");
            // Best effort: a sheet-fed device has no feeder to switch. The
            // nScan 690gt answers TWRC_SUCCESS here and changes nothing.
            if let Err(error) =
                self.set_capability(crate::twain::cap::FEEDERENABLED, TwValue::Bool(feeder))
            {
                log::debug!("CAP_FEEDERENABLED = {feeder} not applied: {error}");
            }
            if request.is_duplex() {
                // Mandatory, and decided by the read-back: a duplex pass that
                // quietly returns fronts only is a missing page in a chart.
                self.require_capability(crate::twain::cap::DUPLEXENABLED, TwValue::Bool(true))?;
            } else if let Err(error) =
                self.set_capability(crate::twain::cap::DUPLEXENABLED, TwValue::Bool(false))
            {
                log::debug!("CAP_DUPLEXENABLED = false not applied: {error}");
            }
        }

        let pixel_type = match request.mode.as_str() {
            "Lineart" => Some(crate::twain::pixel_type::BW),
            "Gray" => Some(crate::twain::pixel_type::GRAY),
            "Color" => Some(crate::twain::pixel_type::RGB),
            _ => None,
        };
        if let Some(pixel_type) = pixel_type {
            self.require_capability(crate::twain::cap::PIXELTYPE, TwValue::U32(pixel_type))?;
        }

        if request.resolution > 0 {
            let per_unit = crate::twain::per_unit_from_dpi(f64::from(request.resolution), unit);
            let value = TwValue::Fixed(crate::twain::f64_to_fix32(per_unit));
            self.require_capability(crate::twain::cap::XRESOLUTION, value.clone())?;
            self.require_capability(abi::ICAP_YRESOLUTION, value)?;
        }

        // No progress dialog from the driver: this is the headless path.
        if let Err(error) = self.set_capability(abi::CAP_INDICATORS, TwValue::Bool(false)) {
            log::debug!("CAP_INDICATORS = false not applied: {error}");
        }

        // A source that can see its own paper path and says it is empty is
        // answered here, as the operator-actionable error. Measured on the
        // nScan 690gt: with no card, `MSG_ENABLEDS` blocks ~6 s and then fails
        // with the generic `TWCC_OPERATIONERROR`, which says nothing useful -
        // while `CAP_FEEDERLOADED` already reads FALSE. Only trusted when the
        // source claims `CAP_PAPERDETECTABLE`; otherwise FALSE may just mean
        // "cannot tell".
        let flag = |session: &mut Self, cap: u16| {
            session
                .try_capability(cap)
                .and_then(|container| container.current().and_then(TwValue::as_bool))
        };
        if flag(self, abi::CAP_PAPERDETECTABLE) == Some(true)
            && flag(self, crate::twain::cap::FEEDERLOADED) == Some(false)
        {
            return Err(TwainError::PaperEmpty);
        }

        self.enable(false, 0)?;
        self.wait_ready(ready_timeout)?;
        let pages = self.transfer_images().map_err(|error| match error {
            crate::twain::transfer::TransferError::Dsm(error) => error,
            other => TwainError::Driver {
                detail: other.to_string(),
            },
        })?;
        self.disable()?;
        if pages.is_empty() {
            return Err(TwainError::PaperEmpty);
        }
        Ok(pages)
    }

    /// `MSG_DISABLEDS`. Moves 6 → 5.
    ///
    /// # Errors
    /// The mapped failure for a refusal. Teardown deliberately does not use this.
    pub fn disable(&mut self) -> Result<(), TwainError> {
        self.send(
            Triplet::new(
                crate::twain::dg::CONTROL,
                crate::twain::dat::USERINTERFACE,
                crate::twain::msg::DISABLEDS,
            ),
            Item::None,
        )
        .map(|_| ())
    }

    /// The buffer size to use for memory transfer, from
    /// `DAT_SETUPMEMXFER / MSG_GET`.
    ///
    /// `Preferred` wins; a source that leaves it zero falls back to `MaxBufSize`
    /// then `MinBufSize`, because old sources do leave it zero and a zero-sized
    /// buffer is not a buffer.
    ///
    /// # Errors
    /// The mapped failure for a refusal, or [`TwainError::Protocol`] if the
    /// source answered with something that is not a size triple.
    pub fn preferred_buffer(&mut self) -> Result<usize, TwainError> {
        let item = self.send(
            crate::twain::transfer::TRIPLET_SETUP_MEM_GET,
            Item::SetupMemXfer {
                min: 0,
                max: 0,
                preferred: 0,
            },
        )?;
        let Item::SetupMemXfer {
            min,
            max,
            preferred,
        } = item
        else {
            return Err(TwainError::Protocol {
                detail: "DAT_SETUPMEMXFER answered with no sizes".to_owned(),
            });
        };
        Ok([preferred, max, min]
            .into_iter()
            .find(|size| *size > 0)
            .map_or(0, |size| usize::try_from(size).unwrap_or(0)))
    }

    /// `DAT_IMAGEINFO / MSG_GET`.
    ///
    /// # Errors
    /// The mapped failure for a refusal, or [`TwainError::Protocol`] if the
    /// source answered with no description.
    pub fn image_info(&mut self) -> Result<ImageInfo, TwainError> {
        let item = self.send(
            crate::twain::transfer::TRIPLET_IMAGEINFO_GET,
            Item::ImageInfo(ImageInfo::default()),
        )?;
        match item {
            Item::ImageInfo(info) => Ok(info),
            _ => Err(TwainError::Protocol {
                detail: "DAT_IMAGEINFO answered with no description".to_owned(),
            }),
        }
    }

    /// One `DAT_IMAGEMEMXFER / MSG_GET` strip into `buffer`.
    ///
    /// Returns the strip's geometry and whether the source said this was the
    /// last strip of the image (`TWRC_XFERDONE`). The caller —
    /// [`crate::twain::transfer::transfer_memory`] — owns the buffer and the length
    /// discipline; this only moves one strip.
    ///
    /// # Errors
    /// The mapped failure for a refusal, or [`TwainError::Protocol`] if the
    /// source answered with no transfer block.
    pub fn mem_xfer_strip(
        &mut self,
        buffer: &mut crate::twain::transfer::StripBuffer,
    ) -> Result<(MemXfer, bool), TwainError> {
        let (reply, item) = self.strip(buffer);
        let Item::MemXfer(xfer) = item else {
            return Err(TwainError::Protocol {
                detail: "DAT_IMAGEMEMXFER answered with no transfer block".to_owned(),
            });
        };
        Ok((xfer, reply.rc == crate::twain::rc::XFERDONE))
    }

    /// The raw strip call, split out so the reply code and the payload can both
    /// be returned without a second borrow of `self`.
    fn strip(
        &mut self,
        buffer: &mut crate::twain::transfer::StripBuffer,
    ) -> (Reply, Item) {
        self.dsm.exchange(crate::twain::transfer::TRIPLET_IMAGEMEM_GET, buffer.as_item())
    }

    /// `DAT_PENDINGXFERS / MSG_ENDXFER`, returning what is still queued.
    ///
    /// # Errors
    /// The mapped failure for a refusal.
    pub fn end_xfer(&mut self) -> Result<(u16, bool), TwainError> {
        let item = self.send(
            Triplet::new(
                crate::twain::dg::CONTROL,
                crate::twain::dat::PENDINGXFERS,
                crate::twain::msg::ENDXFER,
            ),
            Item::PendingXfers {
                count: 0,
                end_of_job: false,
            },
        )?;
        Ok(match item {
            Item::PendingXfers {
                count,
                end_of_job,
            } => (count, end_of_job),
            _ => (0, true),
        })
    }

    /// Assemble every pending image through memory transfer.
    ///
    /// # Errors
    /// Whatever [`crate::twain::transfer::transfer_memory`] reports.
    pub fn transfer_images(&mut self) -> Result<Vec<crate::twain::transfer::TransferredImage>, crate::twain::transfer::TransferError> {
        crate::twain::transfer::transfer_memory(&mut self.dsm)
    }
}

// ---------------------------------------------------------------------------
// Capability container marshalling
// ---------------------------------------------------------------------------
//
// Deliberately written over `&[u8]`/`Vec<u8>` rather than over the `TW_*` structs,
// and deliberately **outside** `#[cfg(windows)]`:
//
// * The byte layout is the part that is easy to get silently wrong — a container
//   whose `ItemType` disagrees with the width it implies is read back as garbage
//   by the driver, and nothing fails loudly.
// * Written this way it is testable on Linux. Written as `*mut TW_CAPABILITY`
//   arithmetic inside `native`, it would only ever be type-checked.
//
// The Windows backend's whole job is then to copy these bytes into a DSM-allocated
// handle and copy the driver's bytes out again.

/// Width in bytes of one item in an `ItemList`, or `None` for a type with no
/// fixed width.
///
/// Items in `TW_ARRAY::ItemList` and `TW_ENUMERATION::ItemList` are packed at
/// their own width, with no per-item padding: a `TWTY_UINT8` list is one byte per
/// item, not one byte padded to two. **That packing is the one layout assumption
/// here the header alone does not settle**, and it is on the Windows verification
/// list. Note this is *not* the width of a `TW_ONEVALUE::Item` slot - see
/// [`slot_width`].
#[must_use]
pub fn item_width(item_type: u16) -> Option<usize> {
    use crate::twain::abi;
    Some(match item_type {
        abi::TWTY_INT8 | abi::TWTY_UINT8 => 1,
        // `TW_BOOL` is `unsigned short` in twain.h - two bytes, not one. Sized
        // as one byte, a `TW_ENUMERATION` of `{FALSE, TRUE}` (the usual shape of
        // `CAP_FEEDERENABLED`) decodes as `{false, false}`.
        abi::TWTY_INT16 | abi::TWTY_UINT16 | abi::TWTY_BOOL => 2,
        abi::TWTY_INT32 | abi::TWTY_UINT32 | abi::TWTY_FIX32 | abi::TWTY_HANDLE => 4,
        abi::TWTY_STR32 => 34,
        abi::TWTY_STR64 => 66,
        abi::TWTY_STR128 => 130,
        abi::TWTY_STR255 => 256,
        abi::TWTY_STR1024 => 1026,
        abi::TWTY_UNI512 => 1024,
        _ => return None,
    })
}

/// Round up to the 2-byte boundary TWAIN containers align items to.
#[must_use]
pub const fn align2(len: usize) -> usize {
    len.saturating_add(1) & !1
}

/// The width of a value slot in `TW_ONEVALUE::Item` or in `TW_RANGE`.
///
/// **Not** the item width. The header declares these fields as `TW_UINT32`:
///
/// ```c
/// typedef struct { TW_UINT16 ItemType; TW_UINT32 Item; } TW_ONEVALUE;
/// ```
///
/// so a `TWTY_UINT8` capability still occupies a 4-byte slot, and a container
/// sized by the item width instead is under-allocated by two bytes per slot -
/// which the driver reads back as a truncated container rather than rejecting.
/// `TW_ARRAY` and `TW_ENUMERATION` are different: their `ItemList` is packed at
/// the item's own width, and that is what [`item_width`] is for.
///
/// `None` for a type with no 4-byte representation, i.e. the string types: a
/// string in a `TW_ONEVALUE` is a *pointer* in the `Item` field, which is
/// 32-bit-only and broken on `x86_64`. This crate never sends one.
#[must_use]
pub fn slot_width(item_type: u16) -> Option<usize> {
    item_width(item_type).filter(|width| *width <= 4).map(|_| 4)
}

/// The widest `TWTY_*` that represents every value in `values` losslessly.
///
/// A container declares one `ItemType` for all its items, so the type has to fit
/// the largest of them. Taking it from the first value - the obvious
/// implementation - silently truncates every later one: `[75, 300, 1200]`
/// encoded as `TWTY_UINT8` becomes `[75, 44, 176]`, which is a resolution list
/// that looks plausible and is wrong.
#[must_use]
pub fn item_type_for(values: &[TwValue]) -> u16 {
    use crate::twain::abi;
    values
        .iter()
        .map(item_type_of)
        .max_by_key(|t| match t {
            t if *t == abi::TWTY_UINT8 => 0,
            t if *t == abi::TWTY_UINT16 => 1,
            _ => 2,
        })
        .unwrap_or(abi::TWTY_UINT16)
}

/// The `TWTY_*` this value should be written as.
///
/// `TwValue` collapses several TWAIN types together (`I32` covers `INT8` through
/// `INT32`), so writing needs a type the caller or the capability implies. This
/// picks the narrowest lossless one. **That is only a fallback.** The item type
/// of a capability is fixed by the specification, not by the value, so a
/// `MSG_SET` goes through [`encode_set`] and [`cap_item_type`] first and only
/// reaches this for a capability that table does not know.
#[must_use]
pub fn item_type_of(value: &TwValue) -> u16 {
    use crate::twain::abi;
    match value {
        TwValue::Bool(_) => abi::TWTY_BOOL,
        TwValue::Fixed(_) => abi::TWTY_FIX32,
        TwValue::Str(_) => abi::TWTY_STR32,
        TwValue::I32(v) => {
            if u8::try_from(*v).is_ok() {
                abi::TWTY_UINT8
            } else if u16::try_from(*v).is_ok() {
                abi::TWTY_UINT16
            } else {
                abi::TWTY_UINT32
            }
        }
        TwValue::U32(v) => {
            if u8::try_from(*v).is_ok() {
                abi::TWTY_UINT8
            } else if u16::try_from(*v).is_ok() {
                abi::TWTY_UINT16
            } else {
                abi::TWTY_UINT32
            }
        }
    }
}

/// Encode one item's payload into `out`, at the item type's own width.
///
/// Every narrowing here is *demanded by the item type*: writing a `TWTY_UINT8`
/// item is by definition writing one byte, so a value that does not fit is
/// truncated by the format, not by this function. The caller picks the item type
/// ([`item_type_for`] picks one that fits every value in a container), so the
/// truncation this would otherwise hide is already excluded upstream.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn encode_item(value: &TwValue, item_type: u16, out: &mut Vec<u8>) -> bool {
    use crate::twain::abi;
    let Some(width) = item_width(item_type) else {
        return false;
    };
    let start = out.len();
    match item_type {
        abi::TWTY_BOOL => out.push(u8::from(match value {
            TwValue::Bool(v) => *v,
            other => other.as_bool().unwrap_or(false),
        })),
        abi::TWTY_UINT8 | abi::TWTY_INT8 => match integer_bits(value) {
            Some(v) => out.push(v as u8),
            None => return false,
        },
        abi::TWTY_UINT16 | abi::TWTY_INT16 => match integer_bits(value) {
            Some(v) => out.extend_from_slice(&(v as u16).to_le_bytes()),
            None => return false,
        },
        abi::TWTY_UINT32 | abi::TWTY_INT32 | abi::TWTY_HANDLE => match integer_bits(value) {
            Some(v) => out.extend_from_slice(&v.to_le_bytes()),
            None => return false,
        },
        abi::TWTY_FIX32 => {
            let fixed = match value {
                TwValue::Fixed(f) => *f,
                other => match other.as_f64() {
                    Some(v) => crate::twain::f64_to_fix32(v),
                    None => return false,
                },
            };
            // Field order, not integer order: `Whole` first. See `decode_item`.
            out.extend_from_slice(&fixed.whole.to_le_bytes());
            out.extend_from_slice(&fixed.frac.to_le_bytes());
        }
        // A string item inside a container is stored inline, but in a
        // `TW_ONEVALUE`/`TW_RANGE` slot it is a *pointer*, which is 32-bit-only
        // and broken on x86_64. This crate never SETs a string capability, so
        // refusing is strictly better than emitting a pointer that may not fit.
        _ => return false,
    }
    if out.len() - start < width {
        out.resize(start + width, 0);
    }
    true
}

/// The two's-complement bits of an integer-like value, so a negative `I32`
/// (`CAP_XFERCOUNT = -1`) can be written into a signed item type.
#[allow(clippy::cast_sign_loss)]
fn integer_bits(value: &TwValue) -> Option<u32> {
    match value {
        TwValue::I32(v) => Some(*v as u32),
        other => other.as_u32(),
    }
}

/// The `TWTY_*` the TWAIN specification assigns to a capability this crate
/// writes.
///
/// The item type of a capability is fixed by the specification, not implied by
/// the value: `ICAP_XFERMECH = 2` is a `TW_UINT16` however small 2 is. Choosing
/// the narrowest type that fits the value ([`item_type_of`]) writes
/// `TWTY_UINT8`, which a strict source refuses.
#[must_use]
pub fn cap_item_type(cap: u16) -> Option<u16> {
    use crate::twain::abi;
    Some(match cap {
        abi::ICAP_UNITS
        | abi::ICAP_PIXELTYPE
        | abi::ICAP_XFERMECH
        | abi::ICAP_BITDEPTH
        | abi::ICAP_COMPRESSION
        | abi::ICAP_SUPPORTEDSIZES => abi::TWTY_UINT16,
        abi::CAP_XFERCOUNT => abi::TWTY_INT16,
        abi::ICAP_XRESOLUTION | abi::ICAP_YRESOLUTION => abi::TWTY_FIX32,
        abi::CAP_FEEDERENABLED
        | abi::CAP_DUPLEXENABLED
        | abi::CAP_INDICATORS
        | abi::CAP_AUTOFEED => abi::TWTY_BOOL,
        _ => return None,
    })
}

/// Build the container bytes for a `MSG_SET` of `cap`.
///
/// A `TW_ONEVALUE` for a capability in [`cap_item_type`] is written with the
/// specification's item type; everything else falls back to
/// [`encode_container`].
#[must_use]
pub fn encode_set(cap: u16, container: &CapContainer) -> Option<(u16, Vec<u8>)> {
    if let (CapContainer::One(value), Some(item_type)) = (container, cap_item_type(cap)) {
        let mut out = Vec::new();
        out.extend_from_slice(&item_type.to_le_bytes());
        if !encode_item(value, item_type, &mut out) {
            return None;
        }
        out.resize(6, 0);
        return Some((crate::twain::abi::TWON_ONEVALUE, out));
    }
    encode_container(container)
}

/// Build the container bytes for a `MSG_SET`.
///
/// Returns `(ConType, bytes)` where `bytes` is exactly what goes in the
/// DSM-allocated handle after the `TW_CAPABILITY` header. `None` means this
/// container cannot be sent — a string-typed `ONEVALUE`, whose payload is a
/// pointer into memory this call does not own, or an unknown item type.
#[must_use]
pub fn encode_container(container: &CapContainer) -> Option<(u16, Vec<u8>)> {
    use crate::twain::abi;
    match container {
        CapContainer::One(value) => {
            let item_type = item_type_of(value);
            slot_width(item_type)?;
            let mut out = Vec::new();
            out.extend_from_slice(&item_type.to_le_bytes());
            let before = out.len();
            if !encode_item(value, item_type, &mut out) {
                return None;
            }
            out.resize(before + 4, 0);
            Some((abi::TWON_ONEVALUE, out))
        }
        CapContainer::Array(values) => {
            let item_type = item_type_for(values);
            let mut out = Vec::new();
            out.extend_from_slice(&item_type.to_le_bytes());
            out.extend_from_slice(&u32::try_from(values.len()).unwrap_or(u32::MAX).to_le_bytes());
            for value in values {
                if !encode_item(value, item_type, &mut out) {
                    return None;
                }
            }
            Some((abi::TWON_ARRAY, out))
        }
        CapContainer::Enum {
            values,
            current,
            default,
        } => {
            let item_type = item_type_for(values);
            let mut out = Vec::new();
            out.extend_from_slice(&item_type.to_le_bytes());
            out.extend_from_slice(&u32::try_from(values.len()).unwrap_or(u32::MAX).to_le_bytes());
            out.extend_from_slice(
                &current
                    .map_or(u32::from(u16::MAX), |i| u32::try_from(i).unwrap_or(u32::MAX))
                    .to_le_bytes(),
            );
            out.extend_from_slice(
                &default
                    .map_or(u32::from(u16::MAX), |i| u32::try_from(i).unwrap_or(u32::MAX))
                    .to_le_bytes(),
            );
            for value in values {
                if !encode_item(value, item_type, &mut out) {
                    return None;
                }
            }
            Some((abi::TWON_ENUMERATION, out))
        }
        CapContainer::Range {
            min,
            max,
            step,
            default,
            current,
        } => {
            // The widest of the five, for the same reason as an array: one
            // `ItemType` covers all of them, and taking it from `MinValue` alone
            // truncates a larger `MaxValue` to one byte.
            let item_type = item_type_for(&[
                min.clone(),
                max.clone(),
                step.clone(),
                default.clone(),
                current.clone(),
            ]);
            slot_width(item_type)?;
            let mut out = Vec::new();
            out.extend_from_slice(&item_type.to_le_bytes());
            for value in [min, max, step, default, current] {
                let before = out.len();
                if !encode_item(value, item_type, &mut out) {
                    return None;
                }
                out.resize(before + 4, 0);
            }
            Some((abi::TWON_RANGE, out))
        }
        CapContainer::Unknown => None,
    }
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at + 4)?.try_into().ok()?,
    ))
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

/// Decode one item of the given type starting at `at`.
///
/// Reading at the *item* width is correct for a `TW_UINT32` slot too: everything
/// is little-endian, so the low `width` bytes of a 4-byte slot are the value.
fn decode_item(bytes: &[u8], at: usize, item_type: u16) -> Option<(TwValue, usize)> {
    use crate::twain::abi;
    let width = item_width(item_type)?;
    let end = at.checked_add(width)?;
    if end > bytes.len() {
        return None;
    }
    let value = match item_type {
        abi::TWTY_INT8 => TwValue::I32(i32::from(i8::from_ne_bytes([bytes[at]]))),
        abi::TWTY_UINT8 => TwValue::U32(u32::from(bytes[at])),
        abi::TWTY_BOOL => {
            TwValue::Bool(u16::from_le_bytes(bytes[at..at + 2].try_into().ok()?) != 0)
        }
        abi::TWTY_INT16 => TwValue::I32(i32::from(i16::from_le_bytes(
            bytes[at..at + 2].try_into().ok()?,
        ))),
        abi::TWTY_UINT16 => TwValue::U32(u32::from(u16::from_le_bytes(
            bytes[at..at + 2].try_into().ok()?,
        ))),
        abi::TWTY_INT32 => TwValue::I32(i32::from_le_bytes(bytes[at..at + 4].try_into().ok()?)),
        abi::TWTY_UINT32 | abi::TWTY_HANDLE => {
            TwValue::U32(u32::from_le_bytes(bytes[at..at + 4].try_into().ok()?))
        }
        // `TW_FIX32` is `struct { TW_INT16 Whole; TW_UINT16 Frac; }`: `Whole`
        // comes FIRST in memory. That is not the byte order of the 16.16
        // integer `TwFix32::to_bits` models (there `Whole` is the high half),
        // so the two fields are read separately. Reading the four bytes as one
        // little-endian i32 swaps them: the nScan 690gt's 300 dpi came back as
        // `Whole = 0, Frac = 300`, i.e. 0.0046 dpi, and the resolution list
        // decoded as empty.
        abi::TWTY_FIX32 => TwValue::Fixed(crate::twain::TwFix32 {
            whole: i16::from_le_bytes(bytes[at..at + 2].try_into().ok()?),
            frac: u16::from_le_bytes(bytes[at + 2..at + 4].try_into().ok()?),
        }),
        abi::TWTY_STR32 | abi::TWTY_STR64 | abi::TWTY_STR128 | abi::TWTY_STR255 => {
            // A string item is stored inline in a container: the bytes are the
            // string itself, NUL-terminated and zero-padded to the type's width.
            let raw = &bytes[at..end];
            let end_nul = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
            TwValue::Str(String::from_utf8_lossy(&raw[..end_nul]).into_owned())
        }
        _ => return None,
    };
    Some((value, end))
}

/// Decode the container bytes a driver filled in.
///
/// Never panics on malformed input: a truncated or unknown container decodes to
/// [`CapContainer::Unknown`], which this crate treats as "the driver did not
/// say" rather than as an error, so one bad capability cannot fail a scan.
#[must_use]
pub fn decode_container(con_type: u16, bytes: &[u8]) -> CapContainer {
    decode_container_inner(con_type, bytes).unwrap_or(CapContainer::Unknown)
}

fn decode_container_inner(con_type: u16, bytes: &[u8]) -> Option<CapContainer> {
    use crate::twain::abi;
    match con_type {
        abi::TWON_ONEVALUE => {
            let item_type = read_u16(bytes, 0)?;
            slot_width(item_type)?;
            let (value, _) = decode_item(bytes, 2, item_type)?;
            Some(CapContainer::One(value))
        }
        abi::TWON_ARRAY => {
            let item_type = read_u16(bytes, 0)?;
            let count = read_u32(bytes, 2)?;
            let count = usize::try_from(count).ok()?;
            let mut at = 6usize;
            let mut values = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let (value, next) = decode_item(bytes, at, item_type)?;
                values.push(value);
                at = next;
            }
            Some(CapContainer::Array(values))
        }
        abi::TWON_ENUMERATION => {
            let item_type = read_u16(bytes, 0)?;
            let count = read_u32(bytes, 2)?;
            let count = usize::try_from(count).ok()?;
            let current = read_u32(bytes, 6)?;
            let default = read_u32(bytes, 10)?;
            let mut at = 14usize;
            let mut values = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                let (value, next) = decode_item(bytes, at, item_type)?;
                values.push(value);
                at = next;
            }
            let index = |i: u32| usize::try_from(i).ok().filter(|i| *i < count);
            Some(CapContainer::Enum {
                values,
                current: index(current),
                default: index(default),
            })
        }
        abi::TWON_RANGE => {
            let item_type = read_u16(bytes, 0)?;
            let mut at = 2usize;
            let mut parts = Vec::with_capacity(5);
            for _ in 0..5 {
                let (value, _) = decode_item(bytes, at, item_type)?;
                parts.push(value);
                // The five fields are `TW_UINT32` slots, not item-width slots, so
                // the stride is 4 regardless of `ItemType`.
                at += slot_width(item_type)?;
            }
            let [min, max, step, default, current]: [TwValue; 5] =
                <[TwValue; 5]>::try_from(parts).ok()?;
            Some(CapContainer::Range {
                min,
                max,
                step,
                default,
                current,
            })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// The fake DSM
// ---------------------------------------------------------------------------

/// A scripted TWAIN source manager, in software.
///
/// It enforces the state machine, answers capability reads from a script, and
/// can be told to misbehave in each of the ways the failure catalogue records.
/// Everything it can do wrong, it can do wrong reproducibly on a Linux runner.
///
/// ```
/// use paperpath::twain::dsm::{FakeDsm, Session};
/// use paperpath::twain::{TwValue, container};
///
/// let mut dsm = FakeDsm::new();
/// dsm.add_source("Epson ES-400");
/// dsm.set_current(
///     paperpath::twain::cap::XRESOLUTION,
///     container::ENUMERATION,
///     vec![TwValue::U32(600), TwValue::U32(100), TwValue::U32(300)],
/// );
/// let mut session = Session::new(dsm);
/// session.open_dsm(0).unwrap();
/// let sources = session.enumerate().unwrap();
/// session.open_source(0, &sources[0]).unwrap();
/// let caps = session.capabilities().unwrap();
/// assert_eq!(caps.resolutions, vec![100, 300, 600]);
/// ```
/// One scripted `DAT_IMAGEMEMXFER` strip for [`FakeDsm`].
#[derive(Clone, Copy, Debug)]
pub struct ScriptedStrip {
    /// The bytes the source writes into the caller's buffer.
    pub bytes: &'static [u8],
    /// `BytesPerRow`
    pub bytes_per_row: u32,
    /// `Columns`
    pub columns: u32,
    /// `Rows`
    pub rows: u32,
    /// `YOffset`
    pub y_offset: u32,
    /// `XOffset`
    pub x_offset: u32,
    /// This is the image's last strip: answer `TWRC_XFERDONE` instead of
    /// `TWRC_SUCCESS`. (The name predates the first hardware run, when the
    /// terminator was wrongly believed to be `TWRC_ENDOFLIST`.)
    pub end_of_list: bool,
}

impl ScriptedStrip {
    /// A full-width strip of `rows` rows starting at `y_offset`.
    #[must_use]
    pub fn rows_at(bytes: &'static [u8], bytes_per_row: u32, rows: u32, y_offset: u32) -> Self {
        Self {
            bytes,
            bytes_per_row,
            columns: 0,
            rows,
            y_offset,
            x_offset: 0,
            end_of_list: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FakeDsm {
    /// Scripted sources, in enumeration order.
    sources: Vec<SourceIdentity>,
    /// Scripted capability answers, keyed by `CAP_*`.
    caps: Vec<(u16, CapContainer)>,
    /// The state the fake believes it is in.
    state: State,
    /// A scripted failure for one triplet: `(triplet, rc, cc)`.
    fail_next: Option<(Triplet, u16, u16)>,
    /// The condition code `last_condition` reports.
    condition: u16,
    /// Stubborn-driver knob: accept every `MSG_SET` and ignore it, so the
    /// read-back shows the old value. The catalogue's §4.3 driver.
    pub ignore_all_sets: bool,
    /// Stubborn-driver knob: answer `TWRC_CHECKSTATUS` to every `MSG_SET` and
    /// substitute this value. The catalogue's read-back case.
    pub substitute_on_set: Option<TwValue>,
    /// Stubborn-driver knob: refuse `MSG_CLOSEDS` and `MSG_CLOSEDSM`. The
    /// catalogue's crash-on-close driver, minus the crash.
    pub fail_teardown: bool,
    /// Enumeration cursor for `MSG_GETFIRST`/`MSG_GETNEXT`.
    cursor: usize,
    /// Scripted `DAT_SETUPMEMXFER` answer.
    mem_xfer: (u32, u32, u32),
    /// Scripted `DAT_IMAGEINFO` answer.
    image_info: ImageInfo,
    /// Scripted strips, consumed one per `DAT_IMAGEMEMXFER / MSG_GET`.
    strips: VecDeque<ScriptedStrip>,
    /// Scripted `ENDXFER` answers, consumed one per call. Empty means "one
    /// image, then end of job".
    pending: VecDeque<(u16, bool)>,
    /// Stubborn-driver knob: answer every `DAT_SETUPFILEXFER` with this name
    /// instead of the one the host asked for, which is what a source with its own
    /// naming convention does.
    pub file_xfer_substitute: Option<String>,
    /// Stubborn-driver knob: the source calls back into the DSM from inside its
    /// own `DAT_IMAGEMEMXFER` handling — child → host → child, while this call's
    /// reply is still outstanding. The nested call is made from
    /// [`DsmEntry::exchange`] before this call answers, which is the only shape
    /// of re-entrancy Rust can express over a single `&mut`.
    pub reentrant_on_strip: Option<Triplet>,
    /// Every triplet the fake answered, including nested ones, in the order it
    /// saw them.
    pub reentrant_log: Vec<Triplet>,
    /// Every triplet sent, so a test can assert a call was made - or was not.
    pub calls: Vec<Triplet>,
    /// The parent handle `MSG_OPENDSM` was given.
    pub parent: u64,
}

impl Default for FakeDsm {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            caps: Vec::new(),
            // A `FakeDsm` handed to `Session::new` starts where a freshly loaded
            // DSM is: state 2.
            state: State::DsmLoaded,
            fail_next: None,
            condition: 0,
            ignore_all_sets: false,
            substitute_on_set: None,
            fail_teardown: false,
            cursor: 0,
            mem_xfer: (4096, 65536, 16384),
            image_info: ImageInfo::default(),
            strips: VecDeque::new(),
            pending: VecDeque::new(),
            file_xfer_substitute: None,
            reentrant_on_strip: None,
            reentrant_log: Vec::new(),
            calls: Vec::new(),
            parent: 0,
        }
    }
}

impl FakeDsm {
    /// A fake with no sources and no scripted capabilities, in state 2.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a source to the enumeration.
    pub fn add_source(&mut self, product_name: &str) {
        self.sources.push(SourceIdentity {
            dsm_id: u32::try_from(self.sources.len()).unwrap_or(0) + 1,
            manufacturer: String::new(),
            product_name: product_name.to_owned(),
            product_family: String::new(),
            protocol_major: crate::twain::abi::TWON_PROTOCOLMAJOR,
            protocol_minor: crate::twain::abi::TWON_PROTOCOLMINOR,
            supported_groups: crate::twain::dg::IMAGE | crate::twain::dg::CONTROL,
        });
    }

    /// Add a source with a manufacturer, for the id-collision tests.
    pub fn add_source_from(&mut self, identity: SourceIdentity) {
        self.sources.push(identity);
    }

    /// Script the answer to `MSG_GET` on one capability.
    pub fn set_current(&mut self, cap: u16, con_type: u16, values: Vec<TwValue>) {
        let container = match con_type {
            container::ARRAY => CapContainer::Array(values),
            container::ENUMERATION => CapContainer::Enum {
                current: Some(0),
                default: Some(0),
                values,
            },
            container::ONEVALUE => CapContainer::One(values.into_iter().next().unwrap_or(TwValue::U32(0))),
            _ => CapContainer::Unknown,
        };
        self.set_container(cap, container);
    }

    /// Script a `TWON_RANGE` answer.
    pub fn set_range(
        &mut self,
        cap: u16,
        min: TwValue,
        max: TwValue,
        step: TwValue,
        default: TwValue,
        current: TwValue,
    ) {
        self.set_container(
            cap,
            CapContainer::Range {
                min,
                max,
                step,
                default,
                current,
            },
        );
    }

    /// Script an arbitrary container.
    pub fn set_container(&mut self, cap: u16, container: CapContainer) {
        if let Some(entry) = self.caps.iter_mut().find(|(id, _)| *id == cap) {
            entry.1 = container;
        } else {
            self.caps.push((cap, container));
        }
    }

    /// Remove a scripted capability, so a read of it fails the way an
    /// unimplemented source's would.
    pub fn remove_capability(&mut self, cap: u16) {
        self.caps.retain(|(id, _)| *id != cap);
    }

    /// Force the fake's own state, so a test can put the fake somewhere the
    /// client has not walked it to. Only for testing the fake's own enforcement.
    pub fn force_state(&mut self, state: State) {
        self.state = state;
    }

    /// Make the next call matching `triplet` fail with `rc`/`cc`.
    pub fn fail_once(&mut self, triplet: Triplet, rc: u16, cc: u16) {
        self.fail_next = Some((triplet, rc, cc));
    }

    /// Script the `DAT_SETUPMEMXFER` answer as `(MinBufSize, MaxBufSize, Preferred)`.
    pub fn script_mem_xfer(&mut self, min: u32, max: u32, preferred: u32) {
        self.mem_xfer = (min, max, preferred);
    }

    /// Script the `DAT_IMAGEINFO` answer.
    pub fn script_image_info(&mut self, info: ImageInfo) {
        self.image_info = info;
    }

    /// Queue the strips one `DAT_IMAGEMEMXFER / MSG_GET` consumes, in order.
    pub fn script_strips(&mut self, strips: impl IntoIterator<Item = ScriptedStrip>) {
        self.strips.extend(strips);
    }

    /// Queue the `ENDXFER` answers as `(Count, EOJ)`. When the queue runs dry
    /// the fake reports "nothing pending, end of job", i.e. a one-image batch.
    pub fn script_pending(&mut self, pending: impl IntoIterator<Item = (u16, bool)>) {
        self.pending.extend(pending);
    }

    /// The scripted sources, for tests that need the identities directly.
    #[must_use]
    pub fn sources(&self) -> &[SourceIdentity] {
        &self.sources
    }

    /// The `DAT_IMAGEMEMXFER` half of the fake: hand one scripted strip to the
    /// caller's buffer, honouring the real contract that the source writes at
    /// most `buffer_len` bytes and reports the count in `BytesWritten`.
    fn mem_xfer(&mut self, item: Item) -> (Reply, Item) {
        let Item::MemXfer(mut xfer) = item else {
            self.condition = crate::twain::cc::BADVALUE;
            return (
                Reply {
                    rc: crate::twain::rc::FAILURE,
                    cc: crate::twain::cc::BADVALUE,
                },
                item,
            );
        };
        let Some(strip) = self.strips.pop_front() else {
            // Nothing queued: answer like a source with no strip left - zero
            // bytes and XFERDONE - rather than inventing pixels.
            xfer.bytes_written = 0;
            xfer.rows = 0;
            return (
                Reply {
                    rc: crate::twain::rc::XFERDONE,
                    cc: 0,
                },
                Item::MemXfer(xfer),
            );
        };
        let len = strip.bytes.len().min(xfer.buffer_len);
        // SAFETY: the caller owns `xfer.buffer` for at least `xfer.buffer_len`
        // bytes - `StripBuffer` guarantees that - and `len` is clamped to
        // `buffer_len`, so this writes inside the caller's buffer only.
        // `strip.bytes` is a `'static` slice at least `len` bytes long. Miri
        // runs this; it is the only way this copy is ever executed.
        unsafe {
            std::ptr::copy_nonoverlapping(strip.bytes.as_ptr(), xfer.buffer, len);
        }
        xfer.bytes_per_row = strip.bytes_per_row;
        xfer.columns = strip.columns;
        xfer.rows = strip.rows;
        xfer.x_offset = strip.x_offset;
        xfer.y_offset = strip.y_offset;
        xfer.bytes_written = u32::try_from(len).unwrap_or(u32::MAX);
        // The last strip of an image is `TWRC_XFERDONE`. (`TWRC_ENDOFLIST`
        // belongs to `MSG_GETNEXT` walks; the field name predates the first
        // hardware run, which is where the difference was found.)
        let rc = if strip.end_of_list {
            crate::twain::rc::XFERDONE
        } else {
            crate::twain::rc::SUCCESS
        };
        (Reply { rc, cc: 0 }, Item::MemXfer(xfer))
    }

    /// The `DAT_IDENTITY` half of the fake: enumeration walk, open, close.
    fn identity(&mut self, msg: u16, item: Item) -> (Reply, Item) {
        match msg {
            crate::twain::msg::GETFIRST | crate::twain::msg::GETNEXT => {
                if msg == crate::twain::msg::GETFIRST {
                    self.cursor = 0;
                } else {
                    self.cursor += 1;
                }
                let Some(identity) = self.sources.get(self.cursor) else {
                    return (
                        Reply {
                            rc: crate::twain::rc::ENDOFLIST,
                            cc: crate::twain::cc::BUMMER,
                        },
                        item,
                    );
                };
                (Reply::success(), Item::Identity(identity.clone()))
            }
            // All succeed; the ladder itself moved in `exchange`, not here.
            crate::twain::msg::OPENDS | crate::twain::msg::CLOSEDS => (Reply::success(), item),
            other => (
                Reply {
                    rc: crate::twain::rc::FAILURE,
                    cc: crate::twain::cc::BADPROTOCOL,
                },
                Item::Identity(SourceIdentity {
                    dsm_id: u32::from(other),
                    ..SourceIdentity::default()
                }),
            ),
        }
    }

    /// The `DAT_CAPABILITY` half of the fake: answer from the script, honour the
    /// stubborn-driver knobs, and refuse what was never scripted.
    fn capability(&mut self, msg: u16, item: Item) -> (Reply, Item) {
        let Item::Capability { cap, ref container } = item else {
            self.condition = crate::twain::cc::BADVALUE;
            return (
                Reply {
                    rc: crate::twain::rc::FAILURE,
                    cc: crate::twain::cc::BADVALUE,
                },
                item,
            );
        };
        match msg {
            crate::twain::msg::GET | crate::twain::msg::GETCURRENT => {
                let Some((_, scripted)) = self.caps.iter().find(|(id, _)| *id == cap) else {
                    // The honest answer from a source that never implemented the
                    // capability.
                    self.condition = crate::twain::cc::CAPUNSUPPORTED;
                    return (
                        Reply {
                            rc: crate::twain::rc::FAILURE,
                            cc: crate::twain::cc::CAPUNSUPPORTED,
                        },
                        item,
                    );
                };
                let answer = scripted.clone();
                (
                    Reply::success(),
                    Item::Capability {
                        cap,
                        container: Some(answer),
                    },
                )
            }
            crate::twain::msg::SET => {
                if self.ignore_all_sets {
                    // The catalogue's section 4.3 driver: success, and nothing
                    // changed. Only the read-back catches this.
                    return (Reply::success(), item);
                }
                if let Some(substitute) = self.substitute_on_set.clone() {
                    self.set_container(cap, CapContainer::One(substitute));
                    return (
                        Reply {
                            rc: crate::twain::rc::CHECKSTATUS,
                            cc: crate::twain::cc::BUMMER,
                        },
                        item,
                    );
                }
                if let Some(CapContainer::One(value)) = container {
                    self.set_container(cap, CapContainer::One(value.clone()));
                    return (Reply::success(), item);
                }
                self.condition = crate::twain::cc::BADVALUE;
                (
                    Reply {
                        rc: crate::twain::rc::FAILURE,
                        cc: crate::twain::cc::BADVALUE,
                    },
                    item,
                )
            }
            crate::twain::msg::QUERYSUPPORT => (
                Reply::success(),
                Item::Capability { cap, container: None },
            ),
            _ => (
                Reply {
                    rc: crate::twain::rc::FAILURE,
                    cc: crate::twain::cc::CAPBADOPERATION,
                },
                item,
            ),
        }
    }

    /// The transfer-payload half of the fake: the `DAT_*` shapes the transfer
    /// loop reads, each answered from the script. Split out of `exchange` so the
    /// dispatch there stays short enough to read as a dispatch.
    fn transfer_payload(&mut self, triplet: Triplet, item: Item) -> Option<(Reply, Item)> {
        let Triplet { dat, msg, .. } = triplet;
        if dat == crate::twain::abi::DAT_SETUPMEMXFER {
            let (min, max, preferred) = self.mem_xfer;
            return Some((Reply::success(), Item::SetupMemXfer { min, max, preferred }));
        }

        if dat == crate::twain::dat::IMAGEINFO {
            return Some((Reply::success(), Item::ImageInfo(self.image_info)));
        }

        if dat == crate::twain::abi::DAT_IMAGEMEMXFER && msg == crate::twain::msg::GET {
            // Modelled re-entrancy: a real source hands the host live delegates
            // from inside its own transfer handling, and the host calls back while
            // this reply is still outstanding. Doing it here - before this call
            // answers - is the only shape of it Rust can express over one `&mut`,
            // and it is what the re-entrancy test asserts on.
            if let Some(nested) = self.reentrant_on_strip.take() {
                self.reentrant_log.push(triplet);
                let _ = self.exchange(nested, Item::None);
            }
            return Some(self.mem_xfer(item));
        }

        if dat == crate::twain::dat::PENDINGXFERS {
            let (count, end_of_job) = self.pending.pop_front().unwrap_or((0, true));
            return Some((
                Reply::success(),
                Item::PendingXfers {
                    count,
                    end_of_job,
                },
            ));
        }

        if dat == crate::twain::abi::DAT_SETUPFILEXFER {
            let Item::SetupFileXfer { filename, format } = item else {
                self.condition = crate::twain::cc::BADVALUE;
                return Some((
                    Reply {
                        rc: crate::twain::rc::FAILURE,
                        cc: crate::twain::cc::BADVALUE,
                    },
                    item,
                ));
            };
            // A source with its own naming convention answers with a name of its
            // own; the host must record that, not the name it asked for.
            let name = self.file_xfer_substitute.clone().unwrap_or(filename);
            return Some((
                Reply::success(),
                Item::SetupFileXfer {
                    filename: name,
                    format,
                },
            ));
        }

        None
    }
}


impl DsmEntry for FakeDsm {
    fn exchange(&mut self, triplet: Triplet, item: Item) -> (Reply, Item) {
        self.calls.push(triplet);

        if let Some((wanted, rc, cc)) = self.fail_next.take() {
            if wanted == triplet {
                self.condition = cc;
                return (Reply { rc, cc }, item);
            }
            // The scripted failure was for a different call; keep it armed.
            self.fail_next = Some((wanted, rc, cc));
        }

        if self.fail_teardown && is_teardown(triplet) {
            self.condition = crate::twain::cc::BUMMER;
            return (
                Reply {
                    rc: crate::twain::rc::FAILURE,
                    cc: crate::twain::cc::BUMMER,
                },
                item,
            );
        }

        // State enforcement, so a client that sends something illegal in the
        // current state is told so by the fake the way a real DSM would. Having
        // passed, the transition is applied here — once, before any handler
        // returns early — so no handler can forget to move the ladder.
        if let Some(target) = transition_of(triplet)
            && !is_teardown(triplet)
            && !legal_transition(self.state, target)
        {
            self.condition = crate::twain::cc::SEQERROR;
            return (
                Reply {
                    rc: crate::twain::rc::FAILURE,
                    cc: crate::twain::cc::SEQERROR,
                },
                item,
            );
        }
        if let Some(target) = transition_of(triplet) {
            self.state = target;
        }

        let Triplet { dg, dat, msg } = triplet;

        if dg == crate::twain::dg::CONTROL
            && dat == crate::twain::dat::PARENT
            && msg == crate::twain::msg::OPENDSM
            && let Item::Parent(parent) = item
        {
            self.parent = parent;
        }

        if dg == crate::twain::dg::CONTROL && dat == crate::twain::dat::IDENTITY {
            return self.identity(msg, item);
        }

        if dg == crate::twain::dg::CONTROL && dat == crate::twain::dat::CAPABILITY {
            return self.capability(msg, item);
        }

        if dg == crate::twain::dg::CONTROL && dat == crate::twain::dat::STATUS {
            return (Reply::success(), Item::Status(self.condition));
        }

        if let Some(answer) = self.transfer_payload(triplet, item.clone()) {
            return answer;
        }

        // Everything else — enable/disable, endxfer, the transfer triplets —
        // succeeds; its transition was already applied above, before any handler
        // could return early.
        (Reply::success(), item)
    }

    fn last_condition(&mut self) -> u16 {
        self.condition
    }
}

// ---------------------------------------------------------------------------
// The real DSM, Windows only
// ---------------------------------------------------------------------------

/// The real `DSM_Entry`, resolved out of the DSM DLL at runtime.
///
/// Loaded, never linked: putting `twain.dll` in a `#[link]` attribute would make
/// this crate fail to *load* on a machine with no DSM, which turns a missing
/// driver into a missing application. The module name is probed in order and the
/// one that resolved is recorded, because "which DSM did I get" is the first
/// question in any TWAIN support call.
#[cfg(windows)]
pub mod native {
    //! The Windows half.
    //!
    //! First executed against real hardware on 2026-12-11 (64-bit process,
    //! `TWAINDSM.dll`, Ambir nScan 690gt). Before that date this module had only
    //! ever been type-checked, and the first run failed at `LoadLibraryExW`; see
    //! the "Verified on Windows" list on [`WindowsDsm`] for what that bring-up
    //! established and what it did not.

    use super::{DsmEntry, ImageInfo, Item, Reply, Session, Triplet};
    use crate::twain::{abi, CapContainer, SourceIdentity, TwainCapabilities, TwainDevice, TwainError,
        TwainPage, TwainRequest};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{FreeLibrary, GetLastError, HMODULE, HWND};
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LoadLibraryExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
        TranslateMessage, WS_POPUP,
    };

    /// The DSM entry point.
    ///
    /// `extern "system"`, **not** `extern "C"`. The TWAIN header declares
    /// `TW_CALLINGSTYLE` as `PASCAL`, which on i686 is `stdcall` — the callee
    /// pops the arguments. Declaring it `extern "C"` there corrupts the stack.
    /// On x86_64 the two conventions coincide, which is precisely why the bug is
    /// invisible until someone builds the 32-bit broker.
    type DsmEntryFn = unsafe extern "system" fn(
        origin: *mut abi::TW_IDENTITY,
        destination: *mut abi::TW_IDENTITY,
        dg: u32,
        dat: u16,
        msg: u16,
        item: *mut c_void,
    ) -> u16;

    /// The module names probed, in order.
    ///
    /// `TWAINDSM.dll` is the TWAIN Working Group's 2.x DSM (verified: it is in
    /// `System32` on the bring-up machine and loads `twain_64\*.ds`).
    /// `twain_32.dll` is the legacy Microsoft DSM, which only exists 32-bit, so
    /// in a 64-bit process it is expected to fail to load. **The legacy DSM path
    /// is unverified.**
    pub const DSM_MODULES: [&str; 2] = ["TWAINDSM.dll", "twain_32.dll"];

    /// How long [`Session::acquire_images`] waits for `MSG_XFERREADY`.
    pub const READY_TIMEOUT: Duration = Duration::from_secs(60);

    /// Set by the source's callback (or by `MSG_PROCESSEVENT`) on `MSG_XFERREADY`.
    ///
    /// Process-global because the TWAIN callback carries no usable context on
    /// every DSM, and sound as a global because [`DSM_JOB_LOCK`] already makes
    /// TWAIN one-job-at-a-time for the whole process.
    static XFER_READY: AtomicBool = AtomicBool::new(false);
    /// Set on `MSG_CLOSEDSREQ`: the source asked to be disabled.
    static CLOSE_REQUESTED: AtomicBool = AtomicBool::new(false);

    /// The callback registered with `DAT_CALLBACK2 / MSG_REGISTER_CALLBACK`.
    ///
    /// It only records what happened. It must not call back into the DSM: the
    /// source may invoke it from inside `MSG_ENABLEDS`, while [`WindowsDsm::call`]
    /// is still on the stack — the re-entrancy the module docs warn about.
    unsafe extern "system" fn twain_callback(
        _origin: *mut abi::TW_IDENTITY,
        _destination: *mut abi::TW_IDENTITY,
        _dg: u32,
        _dat: u16,
        msg: u16,
        _data: *mut c_void,
    ) -> u16 {
        note_source_message(msg);
        abi::TWRC_SUCCESS
    }

    fn note_source_message(msg: u16) {
        match msg {
            abi::MSG_XFERREADY => XFER_READY.store(true, Ordering::SeqCst),
            abi::MSG_CLOSEDSREQ => CLOSE_REQUESTED.store(true, Ordering::SeqCst),
            _ => {}
        }
    }

    /// A loaded DSM.
    ///
    /// # Verified on Windows (2026-12-11, x86_64, `TWAINDSM.dll`, nScan 690gt)
    ///
    /// 1. **The DSM.** `TWAINDSM.dll` loads with plain `LoadLibraryExW(.., 0)` and
    ///    exports `DSM_Entry`. (The first version passed a `GetModuleHandleEx`
    ///    flag as `dwFlags`, which mapped the DLL in a way that had no exports.)
    /// 2. **The app identity is in/out.** `MSG_OPENDSM` writes `Id` and the
    ///    `DF_DSM2` bit back into the *caller's* `TW_IDENTITY`, so `origin` must
    ///    be passed by address, not as a copy, and must carry `DF_APP2` for the
    ///    DSM to offer `DAT_ENTRYPOINT`.
    /// 3. **`destination` is NULL for DSM-level triplets** and the open source's
    ///    identity for source-level ones.
    /// 4. **A parent window.** This type owns a hidden window and uses it for
    ///    `MSG_OPENDSM` and `MSG_ENABLEDS`; the thread that creates the
    ///    `WindowsDsm` is the thread that must drive it.
    /// 5. **Readiness by callback.** `TWAINDSM.dll` 2.1.4 does not know
    ///    `DAT_CALLBACK2` (its log names it `DAT_NULL`) and accepts
    ///    `DAT_CALLBACK`; the nScan then delivers `MSG_XFERREADY` through it
    ///    *from inside* `MSG_ENABLEDS`, before that call returns.
    ///
    /// # Still unverified
    ///
    /// * **The message pump and the timeout.** Because readiness arrived inside
    ///   `MSG_ENABLEDS` on every run, [`DsmEntry::wait_transfer_ready`] returned
    ///   on its first check each time: `pump_once`, `DAT_EVENT /
    ///   MSG_PROCESSEVENT` and the timeout have executed zero times. It also
    ///   means the timeout does **not** bound the scan itself on this driver -
    ///   `MSG_ENABLEDS` is where the paper moves.
    /// * The legacy `twain_32.dll` DSM (no `DAT_ENTRYPOINT`, `GlobalAlloc`
    ///   memory) — this backend refuses capability calls without `DSM2`.
    /// * A 32-bit build, which is the only way to load a 32-bit-only `.ds`.
    /// * Any source UI (`ShowUI = TRUE`).
    pub struct WindowsDsm {
        module: HMODULE,
        /// Which module name resolved, for error text.
        pub module_name: String,
        entry: DsmEntryFn,
        /// The DSM's own allocator entry points, resolved after `MSG_OPENDSM`.
        /// `None` until state 3 is reached, and on a DSM without `DF_DSM2`.
        mem: Option<DsmMemory>,
        /// The application's identity. The DSM writes into it.
        origin: abi::TW_IDENTITY,
        /// The source currently open, if any. Used as `destination`.
        destination: Option<abi::TW_IDENTITY>,
        /// Identities exactly as the DSM enumerated them, so `MSG_OPENDS` can
        /// hand back the same bytes instead of a lossy reconstruction.
        enumerated: Vec<abi::TW_IDENTITY>,
        /// The hidden parent window.
        hwnd: HWND,
        /// `MSG_OPENDSM` succeeded and `MSG_CLOSEDSM` has not.
        dsm_open: bool,
        /// `MSG_ENABLEDS` succeeded and `MSG_DISABLEDS` has not (state 5+).
        enabled: bool,
        /// `MSG_XFERREADY` was seen and the transfers are not finished (state 6+).
        xfer_ready: bool,
        /// The last condition code read from `DAT_STATUS`.
        condition: u16,
    }

    /// `DSM_MemAllocate` / `DSM_MemFree` / `DSM_MemLock` / `DSM_MemUnlock`.
    ///
    /// Resolved out of `TW_ENTRYPOINT`, never by symbol name: the TWAIN 2.x way
    /// to get them is `DG_CONTROL / DAT_ENTRYPOINT / MSG_GET`.
    struct DsmMemory {
        allocate: unsafe extern "system" fn(u32) -> *mut c_void,
        free: unsafe extern "system" fn(*mut c_void),
        lock: unsafe extern "system" fn(*mut c_void) -> *mut c_void,
        unlock: unsafe extern "system" fn(*mut c_void),
    }

    /// A block allocated through the DSM. Freed by its owner via
    /// [`WindowsDsm::free_block`], not by `Drop`, because `Drop` cannot reach
    /// `self.mem` to get the free function.
    struct DsmBlock {
        handle: *mut c_void,
    }

    /// `TW_STR32` (and friends) into a Rust `String`, stopping at the NUL.
    fn identity_string(field: &[core::ffi::c_char]) -> String {
        let bytes: Vec<u8> = field
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// A Rust `String` into a fixed `TW_STR*` field, truncated to fit and
    /// NUL-terminated.
    fn write_str_field(field: &mut [core::ffi::c_char], value: &str) {
        for slot in field.iter_mut() {
            *slot = 0;
        }
        let limit = field.len().saturating_sub(1);
        for (slot, byte) in field.iter_mut().zip(value.as_bytes().iter().take(limit)) {
            *slot = *byte as core::ffi::c_char;
        }
    }

    /// A zeroed `TW_IDENTITY`. `abi` derives no `Default` — the generated structs
    /// are `Copy + Clone + Debug` only, so the zero value is spelled out.
    fn zero_identity() -> abi::TW_IDENTITY {
        abi::TW_IDENTITY {
            Id: 0,
            Version: abi::TW_VERSION {
                MajorNum: 0,
                MinorNum: 0,
                Language: 0,
                Country: 0,
                Info: [0; 34],
            },
            ProtocolMajor: 0,
            ProtocolMinor: 0,
            SupportedGroups: 0,
            Manufacturer: [0; 34],
            ProductFamily: [0; 34],
            ProductName: [0; 34],
        }
    }

    /// The app-side identity this crate presents to the DSM.
    ///
    /// `DF_APP2` is what tells a 2.x DSM this application will use
    /// `DAT_ENTRYPOINT` memory and callbacks; without it the DSM never sets
    /// `DF_DSM2` and the allocator is unavailable.
    ///
    /// Every string here is structural. The PHI rule on [`crate::twain::TwainError`]
    /// applies to everything that leaves this crate, and the identity strings a
    /// source sends back are the only driver text ever interpolated.
    fn app_identity() -> abi::TW_IDENTITY {
        let mut identity = zero_identity();
        identity.Version.MajorNum = 1;
        identity.Version.MinorNum = 0;
        identity.Version.Language = abi::TWLG_ENGLISH_USA;
        identity.Version.Country = abi::TWCY_USA;
        identity.ProtocolMajor = abi::TWON_PROTOCOLMAJOR;
        identity.ProtocolMinor = abi::TWON_PROTOCOLMINOR;
        identity.SupportedGroups =
            u32::from(abi::DG_CONTROL) | u32::from(abi::DG_IMAGE) | abi::DF_APP2;
        write_str_field(&mut identity.Version.Info, "paperpath");
        write_str_field(&mut identity.Manufacturer, "turnstone");
        write_str_field(&mut identity.ProductFamily, "paperpath");
        write_str_field(&mut identity.ProductName, "paperpath");
        identity
    }

    fn to_raw_identity(identity: &SourceIdentity) -> abi::TW_IDENTITY {
        let mut raw = zero_identity();
        raw.Id = identity.dsm_id;
        raw.ProtocolMajor = identity.protocol_major;
        raw.ProtocolMinor = identity.protocol_minor;
        raw.SupportedGroups = identity.supported_groups;
        write_str_field(&mut raw.Manufacturer, &identity.manufacturer);
        write_str_field(&mut raw.ProductFamily, &identity.product_family);
        write_str_field(&mut raw.ProductName, &identity.product_name);
        raw
    }

    fn from_raw_identity(raw: &abi::TW_IDENTITY) -> SourceIdentity {
        SourceIdentity {
            dsm_id: raw.Id,
            manufacturer: identity_string(&raw.Manufacturer),
            product_name: identity_string(&raw.ProductName),
            product_family: identity_string(&raw.ProductFamily),
            protocol_major: raw.ProtocolMajor,
            protocol_minor: raw.ProtocolMinor,
            supported_groups: raw.SupportedGroups,
        }
    }

    /// The fixed part of each container, i.e. how many bytes may be read before
    /// the container's own header has said how long it is.
    fn container_header_len(con_type: u16) -> Option<usize> {
        match con_type {
            abi::TWON_ONEVALUE | abi::TWON_ARRAY => Some(6),
            abi::TWON_ENUMERATION => Some(14),
            abi::TWON_RANGE => Some(22),
            _ => None,
        }
    }

    /// How many bytes of container a `MSG_GET` reply describes, read from the
    /// container's own header.
    ///
    /// The driver owns the allocation, so the size cannot be assumed — and the
    /// header is `packed(2)`, so every field is read out of a byte slice rather
    /// than through a reference.
    fn container_len(con_type: u16, raw: &[u8]) -> Option<usize> {
        let items_len = |at: usize| -> Option<usize> {
            let item_type = u16::from_le_bytes(raw.get(at..at + 2)?.try_into().ok()?);
            let count = u32::from_le_bytes(raw.get(at + 2..at + 6)?.try_into().ok()?) as usize;
            let width = super::item_width(item_type)?;
            Some(super::align2(count.checked_mul(width)?))
        };
        match con_type {
            abi::TWON_ONEVALUE => {
                let item_type = u16::from_le_bytes(raw.get(0..2)?.try_into().ok()?);
                // `Item` is a `TW_UINT32`, not an item-width slot.
                Some(2 + super::slot_width(item_type)?)
            }
            abi::TWON_ARRAY => Some(6 + items_len(0)?),
            abi::TWON_ENUMERATION => Some(14 + items_len(0)?),
            abi::TWON_RANGE => {
                let item_type = u16::from_le_bytes(raw.get(0..2)?.try_into().ok()?);
                // Five `TW_UINT32` slots, not five item-width slots.
                Some(2 + 5 * super::slot_width(item_type)?)
            }
            _ => None,
        }
    }

    /// A reply for a triplet this backend refuses to forward, because forwarding
    /// it in the current state would hand a driver a null or meaningless payload.
    const fn refused(cc: u16) -> Reply {
        Reply {
            rc: abi::TWRC_FAILURE,
            cc,
        }
    }

    impl WindowsDsm {
        /// Load the DSM, resolve `DSM_Entry`, and create the hidden parent
        /// window. Leaves TWAIN state 2.
        ///
        /// # Errors
        /// [`TwainError::SourceManagerMissing`] naming every module tried.
        pub fn load() -> Result<Self, TwainError> {
            let mut tried = Vec::new();
            for name in DSM_MODULES {
                let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer that
                // outlives the call; a null file handle and zero flags are the
                // documented plain `LoadLibrary` behaviour.
                let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0) };
                if module.is_null() {
                    // SAFETY: reads the calling thread's last-error value.
                    let code = unsafe { GetLastError() };
                    tried.push(format!("{name}: not loadable (error {code})"));
                    continue;
                }
                // `windows-sys` declares the name as `*const u8`, so a byte
                // literal with an explicit NUL - not `c"..."`, whose `c_char` is
                // `i8` on this target.
                const ENTRY_NAME: &[u8] = b"DSM_Entry\0";
                // SAFETY: `module` is a live handle from the call above, and
                // `ENTRY_NAME` is a valid NUL-terminated ASCII buffer whose
                // pointer outlives the call.
                let address = unsafe { GetProcAddress(module, ENTRY_NAME.as_ptr()) };
                let Some(address) = address else {
                    tried.push(format!("{name}: no DSM_Entry export"));
                    unsafe {
                        // SAFETY: `module` came from the `LoadLibraryExW` above
                        // and has not been freed.
                        let _ = FreeLibrary(module);
                    }
                    continue;
                };
                // SAFETY: `GetProcAddress` returned a non-null address for the
                // documented `DSM_Entry` export, whose signature is the one
                // declared by `TW_CALLINGSTYLE` in the TWAIN header.
                let entry = unsafe {
                    std::mem::transmute::<*const c_void, DsmEntryFn>(address as *const c_void)
                };
                return Ok(Self {
                    module,
                    module_name: name.to_owned(),
                    entry,
                    mem: None,
                    origin: app_identity(),
                    destination: None,
                    enumerated: Vec::new(),
                    hwnd: create_hidden_window(),
                    dsm_open: false,
                    enabled: false,
                    xfer_ready: false,
                    condition: 0,
                });
            }
            Err(TwainError::SourceManagerMissing {
                detail: tried.join(", "),
            })
        }

        /// One call through the resolved entry point.
        ///
        /// `origin` is passed **by address of the field**, because the DSM
        /// writes into it (`Id` and `DF_DSM2` on `MSG_OPENDSM`). `destination`
        /// is NULL for a DSM-level triplet and the open source for a
        /// source-level one. A source-level triplet with no source open is
        /// refused here rather than sent to nobody.
        ///
        /// # Safety
        /// `item` must be null or point at the struct the triplet documents,
        /// alive for the whole call.
        unsafe fn call(&mut self, triplet: Triplet, item: *mut c_void, to_source: bool) -> u16 {
            let origin: *mut abi::TW_IDENTITY = &raw mut self.origin;
            let destination: *mut abi::TW_IDENTITY = if to_source {
                let Some(destination) = self.destination.as_mut() else {
                    self.condition = abi::TWCC_SEQERROR;
                    return abi::TWRC_FAILURE;
                };
                std::ptr::from_mut(destination)
            } else {
                std::ptr::null_mut()
            };
            // SAFETY: `entry` is the address of the documented `DSM_Entry`
            // export, declared `extern "system"` so the callee pops its
            // arguments on i686. Both identities are fields of `self` and so
            // outlive the call. `item` is the caller's obligation.
            let rc = unsafe {
                (self.entry)(origin, destination, triplet.dg, triplet.dat, triplet.msg, item)
            };
            log::trace!(
                "DSM_Entry dg={:#06x} dat={:#06x} msg={:#06x} to_source={to_source} -> {}",
                triplet.dg,
                triplet.dat,
                triplet.msg,
                crate::twain::return_name(rc)
            );
            rc
        }

        /// Resolve `TW_ENTRYPOINT`, which is the only way to reach the DSM's
        /// allocator. Only attempted when the DSM set `DF_DSM2`.
        fn resolve_entrypoint(&mut self) {
            let mut entrypoint = abi::TW_ENTRYPOINT {
                Size: u32::try_from(std::mem::size_of::<abi::TW_ENTRYPOINT>()).unwrap_or(u32::MAX),
                DSM_Entry: std::ptr::null_mut(),
                DSM_MemAllocate: std::ptr::null_mut(),
                DSM_MemFree: std::ptr::null_mut(),
                DSM_MemLock: std::ptr::null_mut(),
                DSM_MemUnlock: std::ptr::null_mut(),
            };
            let triplet = Triplet::new(
                crate::twain::dg::CONTROL,
                crate::twain::dat::ENTRYPOINT,
                crate::twain::abi::MSG_GET,
            );
            let rc = unsafe {
                // SAFETY: `entrypoint` is a live `TW_ENTRYPOINT` whose `Size` is
                // set, which is the documented way to ask the DSM to fill it.
                self.call(triplet, std::ptr::from_mut(&mut entrypoint).cast(), false)
            };
            if rc != crate::twain::rc::SUCCESS {
                return;
            }
            let funcs = [
                entrypoint.DSM_MemAllocate,
                entrypoint.DSM_MemFree,
                entrypoint.DSM_MemLock,
                entrypoint.DSM_MemUnlock,
            ];
            if !funcs.iter().all(|f| !f.is_null()) {
                return;
            }
            // SAFETY: these four pointers came from the DSM's own
            // `TW_ENTRYPOINT`, whose members are documented as exactly these four
            // C function types. The null check above is what makes the
            // transmute of a null fn pointer unnecessary.
            self.mem = unsafe {
                Some(DsmMemory {
                    allocate: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "system" fn(u32) -> *mut c_void,
                    >(entrypoint.DSM_MemAllocate),
                    free: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut c_void)>(
                        entrypoint.DSM_MemFree,
                    ),
                    lock: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "system" fn(*mut c_void) -> *mut c_void,
                    >(entrypoint.DSM_MemLock),
                    unlock: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "system" fn(*mut c_void),
                    >(entrypoint.DSM_MemUnlock),
                })
            };
        }

        /// Ask the open source to report `MSG_XFERREADY` / `MSG_CLOSEDSREQ`
        /// through [`twain_callback`]. `DAT_CALLBACK2` first, `DAT_CALLBACK` as
        /// the 2.0-2.2 fallback. A refusal is logged, not fatal: the
        /// `MSG_PROCESSEVENT` pump in [`DsmEntry::wait_transfer_ready`] is the
        /// other way the same messages arrive.
        fn register_callback(&mut self) {
            let proc_address = twain_callback as DsmEntryFn as *mut c_void;
            let mut callback2 = abi::TW_CALLBACK2 {
                CallBackProc: proc_address,
                RefCon: 0,
                Message: 0,
            };
            let rc = unsafe {
                // SAFETY: `callback2` is a live `TW_CALLBACK2` for the whole
                // call, and `twain_callback` is a `'static` function with the
                // `DSM_Entry`-shaped signature the header requires.
                self.call(
                    Triplet::new(crate::twain::dg::CONTROL, abi::DAT_CALLBACK2, abi::MSG_REGISTER_CALLBACK),
                    std::ptr::from_mut(&mut callback2).cast(),
                    true,
                )
            };
            if rc == abi::TWRC_SUCCESS {
                log::debug!("registered DAT_CALLBACK2");
                return;
            }
            let mut callback = abi::TW_CALLBACK {
                CallBackProc: proc_address,
                RefCon: 0,
                Message: 0,
            };
            let rc = unsafe {
                // SAFETY: as above, with the older `TW_CALLBACK` layout.
                self.call(
                    Triplet::new(crate::twain::dg::CONTROL, abi::DAT_CALLBACK, abi::MSG_REGISTER_CALLBACK),
                    std::ptr::from_mut(&mut callback).cast(),
                    true,
                )
            };
            log::debug!("DAT_CALLBACK2 refused; DAT_CALLBACK -> {}", crate::twain::return_name(rc));
        }

        /// Allocate a DSM block and copy `bytes` into it.
        fn alloc_block(&self, bytes: &[u8]) -> Option<DsmBlock> {
            let mem = self.mem.as_ref()?;
            let len = u32::try_from(bytes.len()).ok()?;
            // SAFETY: `allocate` is the DSM's documented allocator and `len`
            // came from the length of a slice this function owns.
            let handle = unsafe { (mem.allocate)(len) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: `lock` returns a pointer to at least `len` bytes for a
            // handle `allocate` just returned, and `bytes.len() == len`.
            unsafe {
                let dst = (mem.lock)(handle);
                if dst.is_null() {
                    (mem.free)(handle);
                    return None;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.cast::<u8>(), bytes.len());
                (mem.unlock)(handle);
            }
            Some(DsmBlock { handle })
        }

        /// Free a block. Each block is freed exactly once, by its owner, after its
        /// last use.
        fn free_block(&self, block: &DsmBlock) {
            if let Some(mem) = &self.mem {
                // SAFETY: `handle` came from this DSM's `DSM_MemAllocate` and has
                // not been freed yet.
                unsafe { (mem.free)(block.handle) }
            }
        }

        /// Read `TW_STATUS`. TWAIN has no error channel, so this is a second
        /// call. The status that explains a failure lives wherever the failure
        /// happened: the source's for a source-level triplet, the DSM's
        /// otherwise.
        fn read_status(&mut self, of_source: bool) -> u16 {
            let mut status = abi::TW_STATUS {
                ConditionCode: crate::twain::abi::TWCC_BUMMER,
                Data: 0,
            };
            let triplet = Triplet::new(crate::twain::dg::CONTROL, crate::twain::dat::STATUS, crate::twain::abi::MSG_GET);
            let of_source = of_source && self.destination.is_some();
            let rc = unsafe {
                // SAFETY: `status` is a live `TW_STATUS` kept alive across the
                // call, and the callee writes only into it.
                self.call(triplet, std::ptr::from_mut(&mut status).cast(), of_source)
            };
            self.condition = if rc == crate::twain::rc::SUCCESS {
                status.ConditionCode
            } else {
                crate::twain::abi::TWCC_BUMMER
            };
            self.condition
        }

        /// `DAT_CAPABILITY`, both directions.
        ///
        /// GET: hand the source a bare `TW_CAPABILITY`; it allocates and fills
        /// the container through the DSM's allocator; lock it, copy out exactly
        /// as many bytes as the container's own header describes, unlock, free.
        /// The bytes go to [`super::decode_container`] — the same function the
        /// portable tests exercise.
        ///
        /// SET: build the container bytes with [`super::encode_set`], allocate
        /// them through the DSM, and point `hContainer` at them. The application
        /// allocated, so the application frees.
        ///
        /// Copy-out is **conditional on the return code**.
        fn capability(
            &mut self,
            triplet: Triplet,
            cap: u16,
            container: &mut Option<CapContainer>,
            to_source: bool,
        ) -> u16 {
            if self.mem.is_none() {
                // No `DF_DSM2`, so no allocator: the legacy-DSM path, which
                // needs `GlobalAlloc` and is not implemented.
                self.condition = abi::TWCC_BADPROTOCOL;
                return crate::twain::rc::FAILURE;
            }
            let mut header = abi::TW_CAPABILITY {
                Cap: cap,
                ConType: abi::TWON_DONTCARE16,
                hContainer: std::ptr::null_mut(),
            };

            let mut payload: Option<DsmBlock> = None;
            if triplet.msg == crate::twain::msg::SET {
                let Some((con_type, bytes)) = container
                    .as_ref()
                    .and_then(|value| super::encode_set(cap, value))
                else {
                    self.condition = abi::TWCC_BADVALUE;
                    return crate::twain::rc::FAILURE;
                };
                let Some(sent) = self.alloc_block(&bytes) else {
                    self.condition = abi::TWCC_LOWMEMORY;
                    return crate::twain::rc::FAILURE;
                };
                header.ConType = con_type;
                header.hContainer = sent.handle;
                payload = Some(sent);
            }

            let rc = unsafe {
                // SAFETY: `header` is a live `TW_CAPABILITY` for the whole call,
                // and `payload` (if any) is freed only after it returns.
                self.call(triplet, std::ptr::from_mut(&mut header).cast(), to_source)
            };

            if let Some(sent) = payload {
                self.free_block(&sent);
            } else if rc == crate::twain::rc::SUCCESS {
                // Copies, because the struct is `packed(2)`.
                let (con_type, handle) = (header.ConType, header.hContainer);
                *container = self.read_container(con_type, handle);
                if !handle.is_null() {
                    self.free_raw(handle);
                }
            }
            rc
        }

        /// Free a handle the *source* allocated, using the DSM's free function.
        fn free_raw(&self, handle: *mut c_void) {
            if let Some(mem) = &self.mem {
                // SAFETY: `handle` was allocated by the DSM during a call made
                // through this same DSM, and is freed exactly once here.
                unsafe { (mem.free)(handle) }
            }
        }

        /// Lock a source-allocated container, copy out exactly the bytes its own
        /// header describes, and decode them.
        fn read_container(&self, con_type: u16, handle: *mut c_void) -> Option<CapContainer> {
            let mem = self.mem.as_ref()?;
            if handle.is_null() {
                return None;
            }
            let header_len = container_header_len(con_type)?;
            // SAFETY: `handle` is a DSM handle the source allocated in response
            // to this call; locking it is the documented way to read it.
            let locked = unsafe { (mem.lock)(handle) };
            if locked.is_null() {
                return None;
            }
            // SAFETY: the source declared this container to be `con_type`, and
            // `header_len` is the fixed part every container of that type has.
            let header = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), header_len) };
            let bytes = match container_len(con_type, header) {
                // SAFETY: `total` was computed from this container's own
                // `ItemType` and item count, which describe the allocation the
                // source made for it.
                Some(total) if total >= header_len => unsafe {
                    std::slice::from_raw_parts(locked.cast::<u8>(), total).to_vec()
                },
                _ => Vec::new(),
            };
            // SAFETY: paired with the lock above.
            unsafe { (mem.unlock)(handle) };
            if bytes.is_empty() {
                return None;
            }
            Some(super::decode_container(con_type, &bytes))
        }

        /// The payload-less teardown triplets.
        ///
        /// [`Session::teardown`] walks all five unconditionally and with no
        /// payload, which is right for the *session* (it must not trust its own
        /// idea of the state) and wrong for a real driver: every one of them
        /// takes a struct, and a null `pData` is a null dereference inside
        /// someone else's DLL. So each is lowered here to its real payload, and
        /// each is **only forwarded when this backend knows it applies** —
        /// otherwise it is refused locally with `TWCC_SEQERROR`.
        fn teardown_step(&mut self, triplet: Triplet) -> Reply {
            let Triplet { dat, msg, .. } = triplet;
            match (dat, msg) {
                (crate::twain::dat::PENDINGXFERS, crate::twain::msg::ENDXFER | crate::twain::msg::RESET) => {
                    if !self.xfer_ready {
                        return refused(abi::TWCC_SEQERROR);
                    }
                    let mut raw = abi::TW_PENDINGXFERS { Count: 0, EOJ: 0 };
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_PENDINGXFERS`.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), true)
                    };
                    let count = raw.Count;
                    if rc == abi::TWRC_SUCCESS && (msg == crate::twain::msg::RESET || count == 0) {
                        self.xfer_ready = false;
                    }
                    self.finish(rc, true)
                }
                (crate::twain::dat::USERINTERFACE, crate::twain::msg::DISABLEDS) => {
                    if !self.enabled {
                        return refused(abi::TWCC_SEQERROR);
                    }
                    let mut raw = abi::TW_USERINTERFACE {
                        ShowUI: 0,
                        ModalUI: 0,
                        hParent: self.hwnd,
                    };
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_USERINTERFACE`.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), true)
                    };
                    if rc == abi::TWRC_SUCCESS {
                        self.enabled = false;
                        self.xfer_ready = false;
                    }
                    self.finish(rc, true)
                }
                (crate::twain::dat::IDENTITY, crate::twain::msg::CLOSEDS) => {
                    let Some(mut raw) = self.destination else {
                        return refused(abi::TWCC_SEQERROR);
                    };
                    let rc = unsafe {
                        // SAFETY: `raw` is a live copy of the open source's
                        // `TW_IDENTITY`; `MSG_CLOSEDS` goes to the DSM.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), false)
                    };
                    if rc == abi::TWRC_SUCCESS {
                        self.destination = None;
                        self.enabled = false;
                        self.xfer_ready = false;
                    }
                    self.finish(rc, false)
                }
                (crate::twain::dat::PARENT, crate::twain::msg::CLOSEDSM) => {
                    if !self.dsm_open {
                        return refused(abi::TWCC_SEQERROR);
                    }
                    let mut handle = self.hwnd;
                    let rc = unsafe {
                        // SAFETY: `handle` is a live pointer-sized slot.
                        self.call(triplet, std::ptr::from_mut(&mut handle).cast(), false)
                    };
                    if rc == abi::TWRC_SUCCESS {
                        self.dsm_open = false;
                        self.mem = None;
                    }
                    self.finish(rc, false)
                }
                (abi::DAT_IMAGEFILEXFER, crate::twain::msg::GET) => {
                    // The one triplet whose payload really is NULL.
                    let rc = unsafe {
                        // SAFETY: the header specifies a null `pData` here.
                        self.call(triplet, std::ptr::null_mut(), true)
                    };
                    self.finish(rc, true)
                }
                // Anything else with no payload would be a null `pData` handed
                // to a driver that expects a struct.
                _ => refused(abi::TWCC_BADPROTOCOL),
            }
        }

        /// Turn a return code into a [`Reply`], fetching the condition code from
        /// whoever failed.
        fn finish(&mut self, rc: u16, of_source: bool) -> Reply {
            let mut reply = Reply { rc, cc: 0 };
            if rc == crate::twain::rc::FAILURE {
                reply.cc = self.read_status(of_source);
            }
            reply
        }

        /// Offer queued window messages to the source, and dispatch the ones it
        /// does not claim.
        fn pump_once(&mut self) {
            // SAFETY: `MSG` is plain data and all-zero is a valid value.
            let mut message: MSG = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: `message` is a live `MSG`; a null window means "any
                // window or thread message on this thread".
                let got = unsafe {
                    PeekMessageW(&raw mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE)
                };
                if got == 0 {
                    return;
                }
                let mut claimed = false;
                if self.enabled {
                    let mut event = abi::TW_EVENT {
                        pEvent: (&raw mut message).cast(),
                        TWMessage: abi::MSG_NULL,
                    };
                    let rc = unsafe {
                        // SAFETY: `event` and the `MSG` it points at are both
                        // alive for the whole call.
                        self.call(
                            Triplet::new(crate::twain::dg::CONTROL, abi::DAT_EVENT, abi::MSG_PROCESSEVENT),
                            std::ptr::from_mut(&mut event).cast(),
                            true,
                        )
                    };
                    let twain_message = event.TWMessage;
                    note_source_message(twain_message);
                    claimed = rc == abi::TWRC_DSEVENT;
                }
                if !claimed {
                    // SAFETY: `message` was filled by `PeekMessageW` above.
                    unsafe {
                        TranslateMessage(&raw const message);
                        DispatchMessageW(&raw const message);
                    }
                }
            }
        }
    }

    /// A hidden, never-shown top-level window to be the DSM's and the source's
    /// parent. The predefined `STATIC` class is used so no window class has to
    /// be registered (and later unregistered) by a library.
    fn create_hidden_window() -> HWND {
        let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = "paperpath".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: both strings are valid NUL-terminated UTF-16 that outlive the
        // call; every other argument is a documented "none" value. A null
        // result is tolerated by every user of `hwnd`.
        unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        }
    }

    impl DsmEntry for WindowsDsm {
        fn exchange(&mut self, triplet: Triplet, item: Item) -> (Reply, Item) {
            let Triplet { dg, dat, msg } = triplet;
            // Source-level triplets go to the open source; everything the DSM
            // handles itself goes to the DSM with a NULL destination.
            let to_source = dg == crate::twain::dg::IMAGE
                || (dg == crate::twain::dg::CONTROL
                    && matches!(
                        dat,
                        crate::twain::dat::CAPABILITY
                            | crate::twain::dat::USERINTERFACE
                            | crate::twain::dat::PENDINGXFERS
                            | crate::twain::abi::DAT_SETUPMEMXFER
                            | crate::twain::abi::DAT_SETUPFILEXFER
                            | crate::twain::abi::DAT_SETUPFILEXFER2
                    ));

            // Each arm lowers the payload to its `TW_*` struct on the stack,
            // calls, and reads the struct back. Reading back is **conditional on
            // the return code**.
            let (rc, item) = match item {
                Item::None => return (self.teardown_step(triplet), Item::None),
                Item::Parent(parent) => {
                    // `DAT_PARENT` carries a bare `TW_HANDLE` (a window handle),
                    // passed *by address*. A caller with no window of its own
                    // passes 0 and gets this backend's hidden one.
                    if parent != 0 {
                        self.hwnd = parent as HWND;
                    }
                    let mut handle = self.hwnd;
                    let rc = unsafe {
                        // SAFETY: `handle` is a live pointer-sized slot kept
                        // alive across the call.
                        self.call(triplet, std::ptr::from_mut(&mut handle).cast(), false)
                    };
                    if rc == crate::twain::rc::SUCCESS && msg == crate::twain::msg::OPENDSM {
                        self.dsm_open = true;
                        let groups = self.origin.SupportedGroups;
                        let id = self.origin.Id;
                        log::debug!(
                            "{} open: app id {id}, DF_DSM2 {}, parent window {}",
                            self.module_name,
                            groups & abi::DF_DSM2 != 0,
                            if self.hwnd.is_null() { "MISSING" } else { "ok" }
                        );
                        if groups & abi::DF_DSM2 != 0 {
                            self.resolve_entrypoint();
                        }
                    } else if rc == crate::twain::rc::SUCCESS && msg == crate::twain::msg::CLOSEDSM {
                        self.dsm_open = false;
                        self.mem = None;
                    }
                    (rc, Item::Parent(parent))
                }
                Item::Identity(identity) => {
                    // For `MSG_OPENDS`, hand back the exact bytes the DSM
                    // enumerated when we still have them.
                    let mut raw = self
                        .enumerated
                        .iter()
                        .find(|known| {
                            let id = known.Id;
                            msg == crate::twain::msg::OPENDS
                                && id == identity.dsm_id
                                && identity_string(&known.ProductName) == identity.product_name
                        })
                        .copied()
                        .unwrap_or_else(|| to_raw_identity(&identity));
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_IDENTITY` kept alive across
                        // the call; the DSM fills it for enumeration and reads it
                        // for `MSG_OPENDS`.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), false)
                    };
                    if !matches!(rc, crate::twain::rc::SUCCESS | crate::twain::rc::ENDOFLIST) {
                        let reply = self.finish(rc, false);
                        return (reply, Item::Identity(identity));
                    }
                    match msg {
                        crate::twain::msg::GETFIRST => {
                            self.enumerated.clear();
                            if rc == crate::twain::rc::SUCCESS {
                                self.enumerated.push(raw);
                            }
                        }
                        crate::twain::msg::GETNEXT if rc == crate::twain::rc::SUCCESS => {
                            self.enumerated.push(raw);
                        }
                        crate::twain::msg::OPENDS => {
                            self.destination = Some(raw);
                            self.enabled = false;
                            self.xfer_ready = false;
                            XFER_READY.store(false, Ordering::SeqCst);
                            CLOSE_REQUESTED.store(false, Ordering::SeqCst);
                            if self.origin.SupportedGroups & abi::DF_DSM2 != 0 {
                                self.register_callback();
                            }
                        }
                        crate::twain::msg::CLOSEDS => {
                            self.destination = None;
                            self.enabled = false;
                            self.xfer_ready = false;
                        }
                        _ => {}
                    }
                    (rc, Item::Identity(from_raw_identity(&raw)))
                }
                Item::Capability { cap, mut container } => {
                    let rc = self.capability(triplet, cap, &mut container, to_source);
                    (rc, Item::Capability { cap, container })
                }
                Item::Status(_) => {
                    let cc = self.read_status(true);
                    (crate::twain::rc::SUCCESS, Item::Status(cc))
                }
                Item::SetupMemXfer { min, max, preferred } => {
                    let mut raw = abi::TW_SETUPMEMXFER {
                        MinBufSize: min,
                        MaxBufSize: max,
                        Preferred: preferred,
                    };
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_SETUPMEMXFER` kept alive
                        // across the call.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), to_source)
                    };
                    if rc != crate::twain::rc::SUCCESS {
                        let reply = self.finish(rc, true);
                        return (
                            reply,
                            Item::SetupMemXfer {
                                min,
                                max,
                                preferred,
                            },
                        );
                    }
                    (
                        rc,
                        Item::SetupMemXfer {
                            min: raw.MinBufSize,
                            max: raw.MaxBufSize,
                            preferred: raw.Preferred,
                        },
                    )
                }
                Item::ImageInfo(info) => {
                    let mut raw = abi::TW_IMAGEINFO {
                        XResolution: abi::TW_FIX32 {
                            Whole: info.x_resolution.whole,
                            Frac: info.x_resolution.frac,
                        },
                        YResolution: abi::TW_FIX32 {
                            Whole: info.y_resolution.whole,
                            Frac: info.y_resolution.frac,
                        },
                        ImageWidth: info.image_width,
                        ImageLength: info.image_length,
                        SamplesPerPixel: info.samples_per_pixel,
                        BitsPerSample: [0; 8],
                        BitsPerPixel: info.bits_per_pixel,
                        Planar: u16::from(info.planar),
                        PixelType: info.pixel_type,
                        Compression: info.compression,
                    };
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_IMAGEINFO` kept alive
                        // across the call.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), to_source)
                    };
                    if rc != crate::twain::rc::SUCCESS {
                        let reply = self.finish(rc, true);
                        return (reply, Item::ImageInfo(info));
                    }
                    let read = ImageInfo {
                        x_resolution: crate::twain::TwFix32 {
                            whole: raw.XResolution.Whole,
                            frac: raw.XResolution.Frac,
                        },
                        y_resolution: crate::twain::TwFix32 {
                            whole: raw.YResolution.Whole,
                            frac: raw.YResolution.Frac,
                        },
                        image_width: raw.ImageWidth,
                        image_length: raw.ImageLength,
                        samples_per_pixel: raw.SamplesPerPixel,
                        bits_per_pixel: raw.BitsPerPixel,
                        planar: raw.Planar != 0,
                        pixel_type: raw.PixelType,
                        compression: raw.Compression,
                    };
                    (rc, Item::ImageInfo(read))
                }
                Item::MemXfer(xfer) => {
                    let mut raw = abi::TW_IMAGEMEMXFER {
                        Compression: xfer.compression,
                        BytesPerRow: xfer.bytes_per_row,
                        Columns: xfer.columns,
                        Rows: xfer.rows,
                        XOffset: xfer.x_offset,
                        YOffset: xfer.y_offset,
                        BytesWritten: 0,
                        Memory: abi::TW_MEMORY {
                            Flags: crate::twain::transfer::XFER_FLAGS,
                            Length: u32::try_from(xfer.buffer_len).unwrap_or(u32::MAX),
                            TheMem: xfer.buffer.cast(),
                        },
                    };
                    let rc = unsafe {
                        // SAFETY: `raw.Memory.TheMem` is the caller's strip
                        // buffer, valid for `buffer_len` bytes, and `Length`
                        // states exactly that, so the source is never told about
                        // more memory than the caller owns. `raw` is live across
                        // the call.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), to_source)
                    };
                    // `TWRC_SUCCESS` is "a strip, more to come"; `TWRC_XFERDONE`
                    // is "a strip, and it was the last". Both carry pixels.
                    if !matches!(rc, crate::twain::rc::SUCCESS | crate::twain::rc::XFERDONE) {
                        let reply = self.finish(rc, true);
                        return (reply, Item::MemXfer(xfer));
                    }
                    (
                        rc,
                        Item::MemXfer(super::MemXfer {
                            compression: raw.Compression,
                            bytes_per_row: raw.BytesPerRow,
                            columns: raw.Columns,
                            rows: raw.Rows,
                            x_offset: raw.XOffset,
                            y_offset: raw.YOffset,
                            bytes_written: raw.BytesWritten,
                            buffer: xfer.buffer,
                            buffer_len: xfer.buffer_len,
                        }),
                    )
                }
                Item::PendingXfers { .. } => {
                    let mut raw = abi::TW_PENDINGXFERS { Count: 0, EOJ: 0 };
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_PENDINGXFERS` kept alive
                        // across the call.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), to_source)
                    };
                    if rc != crate::twain::rc::SUCCESS {
                        let reply = self.finish(rc, true);
                        return (
                            reply,
                            Item::PendingXfers {
                                count: 0,
                                end_of_job: false,
                            },
                        );
                    }
                    let count = raw.Count;
                    if count == 0 || msg == crate::twain::msg::RESET {
                        // Nothing left: the source dropped back to state 5.
                        self.xfer_ready = false;
                    }
                    (
                        rc,
                        Item::PendingXfers {
                            count,
                            end_of_job: raw.EOJ != 0,
                        },
                    )
                }
                Item::SetupFileXfer { filename, format } => {
                    let mut raw = abi::TW_SETUPFILEXFER {
                        FileName: [0; 256],
                        Format: format,
                        VRefNum: 0,
                    };
                    write_str_field(&mut raw.FileName, &filename);
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_SETUPFILEXFER` kept alive
                        // across the call.
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), to_source)
                    };
                    if rc != crate::twain::rc::SUCCESS {
                        let reply = self.finish(rc, true);
                        return (reply, Item::SetupFileXfer { filename, format });
                    }
                    (
                        rc,
                        Item::SetupFileXfer {
                            filename: identity_string(&raw.FileName),
                            format: raw.Format,
                        },
                    )
                }
                Item::UserInterface { show_ui, parent } => {
                    let mut raw = abi::TW_USERINTERFACE {
                        ShowUI: u16::from(show_ui),
                        ModalUI: 0,
                        hParent: if parent == 0 {
                            self.hwnd
                        } else {
                            parent as HWND
                        },
                    };
                    let enabling =
                        matches!(msg, crate::twain::msg::ENABLEDS | crate::twain::msg::ENABLEDSUIONLY);
                    if enabling {
                        // The source may report readiness from *inside* this
                        // call, so the flags are cleared before it, not after.
                        XFER_READY.store(false, Ordering::SeqCst);
                        CLOSE_REQUESTED.store(false, Ordering::SeqCst);
                    }
                    let rc = unsafe {
                        // SAFETY: `raw` is a live `TW_USERINTERFACE` kept alive
                        // across the call, and `hParent` is a window this thread
                        // owns (or the caller's).
                        self.call(triplet, std::ptr::from_mut(&mut raw).cast(), to_source)
                    };
                    if rc == crate::twain::rc::SUCCESS {
                        if enabling {
                            self.enabled = true;
                        } else if msg == crate::twain::msg::DISABLEDS {
                            self.enabled = false;
                            self.xfer_ready = false;
                        }
                    }
                    (rc, Item::UserInterface { show_ui, parent })
                }
                Item::Event { .. } => {
                    // Events are pumped by `wait_transfer_ready`, on the thread
                    // that owns the window, from real `MSG`s. A synthesised one
                    // from the portable layer is refused.
                    return (refused(crate::twain::abi::TWCC_BADPROTOCOL), item);
                }
            };

            (self.finish(rc, to_source), item)
        }

        fn last_condition(&mut self) -> u16 {
            self.condition
        }

        /// Pump this thread's messages until the source reports
        /// `MSG_XFERREADY`, by callback or by `MSG_PROCESSEVENT`.
        fn wait_transfer_ready(&mut self, timeout: Duration) -> Result<(), TwainError> {
            let started = Instant::now();
            loop {
                if XFER_READY.swap(false, Ordering::SeqCst) {
                    self.xfer_ready = true;
                    return Ok(());
                }
                if CLOSE_REQUESTED.swap(false, Ordering::SeqCst) {
                    return Err(TwainError::Cancelled);
                }
                if started.elapsed() >= timeout {
                    return Err(TwainError::Driver {
                        detail: format!(
                            "no MSG_XFERREADY within {} s of MSG_ENABLEDS",
                            timeout.as_secs()
                        ),
                    });
                }
                self.pump_once();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for WindowsDsm {
        fn drop(&mut self) {
            // SAFETY: `hwnd` (when non-null) is a window this value created on
            // this thread; `module` came from `LoadLibraryExW` in `load` and
            // has not been freed. This type owns exactly one of each.
            unsafe {
                if !self.hwnd.is_null() {
                    let _ = DestroyWindow(self.hwnd);
                }
                let _ = FreeLibrary(self.module);
            }
        }
    }

    /// One TWAIN job at a time, process-wide.
    ///
    /// The DSM is process-global state and many drivers are not re-entrant, so two
    /// threads opening it concurrently is a class of failure that no amount of
    /// per-session care prevents. A single lock is the honest fix: it makes the
    /// serialisation the spec assumes explicit rather than accidental.
    static DSM_JOB_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    /// Open a DSM, drive it with `body`, then tear it down.
    ///
    /// One DSM open per call is deliberate: TWAIN's DSM is process-global state
    /// and many drivers are not re-entrant, so a session that outlives a call is a
    /// session another thread can corrupt. Teardown runs whatever `body` did,
    /// because a page that already transferred is worth more than a clean close.
    fn with_session<T>(
        body: impl FnOnce(&mut Session<WindowsDsm>) -> Result<T, TwainError>,
    ) -> Result<T, TwainError> {
        let lock = DSM_JOB_LOCK.get_or_init(Mutex::default);
        // A poisoned lock means a previous job panicked while the DSM was open.
        // The DSM is not ours to keep, so take it back and let the teardown below
        // put it back to a known state; the panic that poisoned it is already the
        // caller's problem.
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dsm = WindowsDsm::load()?;
        let mut session = Session::new(dsm);
        session.open_dsm(0)?;
        let outcome = body(&mut session);
        session.teardown();
        outcome
    }

    /// Resolve a [`crate::twain::TwainDevice::id`] back to the enumeration index and
    /// identity it came from. TWAIN ids are names, so a source that has gone away
    /// is simply not in the list — which is `DeviceNotFound`, not a stale index.
    fn resolve(
        session: &mut Session<WindowsDsm>,
        device_id: &str,
    ) -> Result<(usize, SourceIdentity), TwainError> {
        let identities = session.enumerate()?;
        let ids = crate::twain::device_ids(&identities);
        let index = ids
            .iter()
            .position(|id| id == device_id)
            .ok_or(TwainError::DeviceNotFound)?;
        Ok((index, identities[index].clone()))
    }

    /// `DG_CONTROL / DAT_IDENTITY / MSG_GETFIRST|GETNEXT` → the picker's list.
    pub fn list_devices() -> Result<Vec<TwainDevice>, TwainError> {
        with_session(|session| {
            let identities = session.enumerate()?;
            let ids = crate::twain::device_ids(&identities);
            Ok(identities
                .iter()
                .zip(ids)
                .map(|(identity, id)| TwainDevice {
                    id,
                    name: identity.product_name.clone(),
                    manufacturer: identity.manufacturer.clone(),
                    description: identity.product_family.clone(),
                })
                .collect())
        })
    }

    /// See [`crate::twain::capabilities`].
    pub fn capabilities(device_id: &str) -> Result<TwainCapabilities, TwainError> {
        with_session(|session| {
            let (index, identity) = resolve(session, device_id)?;
            session.open_source(index, &identity)?;
            session.capabilities()
        })
    }

    /// Run one acquisition and return the pages as **raw pixel rows**.
    ///
    /// This is the whole hardware path — open, negotiate, enable, wait for
    /// `MSG_XFERREADY`, memory transfer, disable, close — and it is what
    /// [`acquire`] runs before it encodes the pages.
    ///
    /// # Errors
    /// As [`crate::twain::acquire`].
    pub fn acquire_raw(
        request: &TwainRequest,
    ) -> Result<Vec<crate::twain::transfer::TransferredImage>, TwainError> {
        with_session(|session| {
            let (index, identity) = resolve(session, &request.device_id)?;
            session.open_source(index, &identity)?;
            session.acquire_images(request, READY_TIMEOUT)
        })
    }

    /// See [`crate::twain::acquire`].
    ///
    /// Runs [`acquire_raw`]'s hardware path and encodes each assembled page to
    /// PNG ([`crate::twain::png`]). A pixel layout the encoder does not know is
    /// [`TwainError::UnsupportedFormat`], never raw rows labelled as PNG.
    pub fn acquire(request: &TwainRequest) -> Result<Vec<TwainPage>, TwainError> {
        let (pages, unit) = with_session(|session| {
            let (index, identity) = resolve(session, &request.device_id)?;
            session.open_source(index, &identity)?;
            let pages = session.acquire_images(request, READY_TIMEOUT)?;
            Ok((pages, session.unit()))
        })?;
        if pages.is_empty() {
            return Err(TwainError::PaperEmpty);
        }
        pages
            .iter()
            .map(|page| crate::twain::png::page_from_transfer(page, unit))
            .collect()
    }
}
