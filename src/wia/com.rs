//! The COM half of WIA access. Every `unsafe` in this crate lives here.
//!
//! Nothing in this module is exported; [`crate`] re-exposes it through a safe
//! surface. Keeping the boundary that sharp is what lets an application that
//! depends on this crate keep `unsafe_code = "deny"`.
//!
//! ## The device and the item are two different property stores
//!
//! A WIA device root and the child item a transfer is actually configured
//! against each have their own `IWiaPropertyStorage`, and **they disagree**.
//! Measured 2026-09-09 on hardware:
//!
//! ```text
//! Epson ES-500W       device: 75, 100, 150, 200, 300, 400, 600
//!                     Feeder item: 100, 300          <- the one that governs
//! Brother MFC-L2820DW Flatbed item: 100, 200, 300
//!                     Feeder  item: 100, 200, 300
//!                     Auto    item: no list at all
//! ```
//!
//! [`capabilities`] therefore reads `WIA_IPS_XRES` and `WIA_IPA_DATATYPE` from
//! [`transfer_item`] — the same function [`acquire`] uses — so the values
//! offered and the values accepted are the same item's by construction. This
//! shipped as a scan dying with `properties 6147 = 200 and 6148 = 200: The
//! parameter is incorrect` on paper the operator had already loaded, because
//! the device list was believed and 200 dpi was offered.
//!
//! ### Known limits
//! - [`transfer_item`] returns the **first** transferable item whatever source the request
//!   names, so on a device exposing several — the Brother exposes `Flatbed`, `Feeder` and `Auto` —
//!   a `Flatbed` request and an `ADF Duplex` request drive the same item. Both Brother items
//!   advertise the same resolutions today, so nothing diverges yet; that is luck, not design.
//!   Selecting the item by the request's source (and reporting a resolution list per source with
//!   it) needs a hardware session with paper loaded to verify a real transfer, which is why it was
//!   not done blind.
//! - The `Auto` item on both bring-up devices exposes no `WIA_IPS_XRES` list, so an item like
//!   it falls back to [`RESOLUTION_LADDER`] — a guess. Nothing selects `Auto` today; if something
//!   ever does, the guess is what would be offered.

use std::sync::{
    Arc,
    Mutex,
    PoisonError,
    atomic::{
        AtomicBool,
        Ordering,
    },
};

use windows::{
    Win32::{
        Devices::ImageAcquisition::{
            DUPLEX,
            FEEDER,
            FRONT_ONLY,
            IWiaDevMgr2,
            IWiaItem2,
            IWiaPropertyStorage,
            IWiaTransfer,
            IWiaTransferCallback,
            IWiaTransferCallback_Impl,
            WIA_DATA_COLOR,
            WIA_DATA_GRAYSCALE,
            WIA_DATA_THRESHOLD,
            WIA_DEVINFO_ENUM_ALL,
            WIA_IPA_DATATYPE,
            WIA_IPA_FIRST,
            WIA_IPA_FORMAT,
            WIA_IPA_TYMED,
            WIA_IPS_DOCUMENT_HANDLING_SELECT,
            WIA_IPS_PAGES,
            WIA_IPS_XRES,
            WIA_IPS_YRES,
            WIA_PROP_FLAG,
            WIA_PROP_LIST,
            WIA_PROP_RANGE,
            WiaDevMgr2,
            WiaImgFmt_BMP,
            WiaImgFmt_EXIF,
            WiaImgFmt_JPEG,
            WiaImgFmt_PNG,
            WiaItemTypeTransfer,
            WiaTransferParams,
        },
        Foundation::{
            E_ABORT,
            E_OUTOFMEMORY,
        },
        System::{
            Com::{
                CLSCTX_LOCAL_SERVER,
                COINIT_APARTMENTTHREADED,
                CoCreateInstance,
                CoInitializeEx,
                CoTaskMemAlloc,
                CoUninitialize,
                IStream,
                STREAM_SEEK_SET,
                StructuredStorage::{
                    CAL,
                    CAUL,
                    PROPSPEC,
                    PROPSPEC_0,
                    PROPVARIANT,
                    PRSPEC_PROPID,
                    PropVariantClear,
                },
            },
            Variant::{
                VT_BSTR,
                VT_CLSID,
                VT_I4,
                VT_UI4,
                VT_VECTOR,
            },
        },
        UI::Shell::SHCreateMemStream,
    },
    core::{
        BSTR,
        GUID,
        Interface,
        implement,
    },
};

use crate::wia::{
    PropertyShape,
    WiaCapabilities,
    WiaDevice,
    WiaError,
    modes_from_attribute,
    resolutions_from_attribute,
};

// WIA property ids. Numeric rather than symbolic because WIA is defined that
// way; each is annotated with what it was observed returning on real hardware
// during bring-up (an Ambir nScan 690gt and an Epson ES-500W).
//
// Device (`IWiaItem2` root) properties:
/// Device id — the opaque string used to re-open this scanner.
const WIA_DIP_DEV_ID: u32 = 2;
/// Manufacturer, e.g. `Ambir Technology, Inc.`.
const WIA_DIP_VEND_DESC: u32 = 3;
/// Description, e.g. `nScan 690gt`.
const WIA_DIP_DEV_DESC: u32 = 4;
/// Friendly name, e.g. `nScan 690gt`.
const WIA_DIP_DEV_NAME: u32 = 7;
/// Bitmask of paper-handling features. Observed `37` on the nScan 690gt, which
/// decodes as `FEEDER | DUPLEX | FRONT_ONLY`.
const WIA_DPS_DOCUMENT_HANDLING_CAPABILITIES: u32 = 3086;
/// Which paper path to use for the next transfer.
const WIA_DPS_DOCUMENT_HANDLING_SELECT: u32 = 3088;
/// Item name, e.g. `Feeder` or `Feeder Back`.
const WIA_IPA_ITEM_NAME: u32 = 4098;
/// Full item path, e.g. `0000\Root\Feeder`.
const WIA_IPA_FULL_ITEM_NAME: u32 = 4099;

/// True optical horizontal resolution. Observed `600` on both bring-up
/// devices; anything above it is interpolation, not detail.
const WIA_DPS_OPTICAL_XRES: u32 = 3090;

// Paper-handling capability bits, from the WIA document-handling bitmask.
/// The device has a sheet feeder.
const CAP_FEEDER: u32 = 0x0001;
/// The device has a flatbed.
const CAP_FLATBED: u32 = 0x0002;
/// The feeder can capture both sides in one pass.
const CAP_DUPLEX: u32 = 0x0004;

/// Resolutions offered when the transfer item advertises no list of its own.
///
/// The item's `WIA_IPS_XRES` attributes are the real answer and are read
/// first — see [`item_resolutions`]. Some items expose nothing at all (an
/// ES-500W's `Auto` item answers with no shape flag and an empty variant), and
/// for those the conventional ladder is offered, capped at the device's true
/// optical resolution. That is a guess, and it is the pre-existing behaviour
/// kept deliberately: an empty picker would be worse than a generous one.
const RESOLUTION_LADDER: [u32; 8] = [75, 100, 150, 200, 300, 400, 600, 1200];

/// `WIA_ERROR_OFFLINE` — the device is registered but not reachable.
///
/// Observed during bring-up on every scanner that was unplugged or asleep,
/// including the USB registration of a scanner that was reachable over the
/// network at the same moment under a second registration.
const WIA_ERROR_OFFLINE: i32 = 0x8021_0005_u32.cast_signed();

/// Ceiling used when a device does not report its optical resolution.
///
/// Some drivers — the WSD one Windows supplies for network scanners among them
/// — omit the property entirely. Offering the whole ladder would advertise 1200
/// dpi on hardware that may top out far below it, so the list stops at the
/// commonest document-scanner maximum instead. `optical_dpi` is reported as `0`
/// in that case, which is the caller's signal that the ceiling is assumed
/// rather than measured.
const ASSUMED_MAX_DPI: u32 = 600;

/// Holds COM initialised for the current thread.
///
/// Declared before any COM pointer in every function here, so it drops *after*
/// them — releasing an interface once COM has been torn down is undefined.
struct ComGuard;

impl ComGuard {
    fn new() -> Result<Self, WiaError> {
        // SAFETY: `CoInitializeEx` is safe to call on any thread; it is
        // reference-counted, so nesting with a caller that already initialised
        // COM is fine and is undone by the matching `CoUninitialize` in `drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            return Err(WiaError::ComInit { detail: hr.message() });
        }
        Ok(Self)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the `CoInitializeEx` in `new`, on the same
        // thread, after every interface acquired in between has been dropped.
        unsafe { CoUninitialize() };
    }
}

/// Read one property as a string, or [`None`] when it is absent or not textual.
fn read_string(storage: &IWiaPropertyStorage, propid: u32) -> Option<String> {
    let spec = PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid },
    };
    let mut value = PROPVARIANT::default();

    // SAFETY: one PROPSPEC in, one PROPVARIANT out, matching the count passed.
    // The PROPVARIANT is zeroed and is cleared below on every path.
    let read = unsafe { storage.ReadMultiple(1, &raw const spec, &raw mut value) };
    if read.is_err() {
        return None;
    }

    // SAFETY: the union is only read through the arm its `vt` tag selects.
    let text = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt == VT_BSTR {
            Some(inner.Anonymous.bstrVal.display().to_string())
        } else {
            None
        }
    };

    // SAFETY: `value` was populated by `ReadMultiple` and is not used again.
    unsafe {
        drop(PropVariantClear(&raw mut value));
    }
    text.filter(|s| !s.trim().is_empty())
}

/// Read one property as a `u32`, or [`None`] when absent or not an integer.
fn read_u32(storage: &IWiaPropertyStorage, propid: u32) -> Option<u32> {
    let spec = PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid },
    };
    let mut value = PROPVARIANT::default();

    // SAFETY: as in `read_string` — matched count, zeroed out-parameter.
    let read = unsafe { storage.ReadMultiple(1, &raw const spec, &raw mut value) };
    if read.is_err() {
        return None;
    }

    // SAFETY: the union is only read through the arm its `vt` tag selects.
    let number = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt == VT_I4 {
            u32::try_from(inner.Anonymous.lVal).ok()
        } else if inner.vt == VT_UI4 {
            Some(inner.Anonymous.ulVal)
        } else {
            None
        }
    };

    // SAFETY: `value` was populated by `ReadMultiple` and is not used again.
    unsafe {
        drop(PropVariantClear(&raw mut value));
    }
    number
}

/// One integer property's attributes: how the driver shaped its valid values,
/// and the vector describing them.
///
/// The shape is not cosmetic — it decides what the elements *mean*. A
/// `WIA_PROP_LIST` vector is `[count, nominal, values…]`, so its first element
/// is how many values follow, not a value. Reading it as one is how a scanner
/// comes to advertise "2 dpi".
struct IntAttribute {
    /// What the `WIA_PROP_*` flags said the vector's layout is.
    shape: PropertyShape,
    /// The vector itself, widened to `i64` so both `VT_I4` and `VT_UI4` fit
    /// without a lossy conversion.
    elems: Vec<i64>,
}

/// Copy a signed integer vector out of a `PROPVARIANT`.
///
/// # Safety
/// `vector` must be the arm the `PROPVARIANT`'s `vt` tag actually selects, and
/// its `pElems` allocation must still be live.
unsafe fn copy_i32s(vector: &CAL) -> Vec<i64> {
    let count = usize::try_from(vector.cElems).unwrap_or(0);
    if count == 0 || vector.pElems.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller guarantees the pointer and count describe one live
    // array; the copy is taken before the variant is cleared.
    unsafe { std::slice::from_raw_parts(vector.pElems, count) }
        .iter()
        .copied()
        .map(i64::from)
        .collect()
}

/// Copy an unsigned integer vector out of a `PROPVARIANT`.
///
/// # Safety
/// As [`copy_i32s`].
unsafe fn copy_u32s(vector: &CAUL) -> Vec<i64> {
    let count = usize::try_from(vector.cElems).unwrap_or(0);
    if count == 0 || vector.pElems.is_null() {
        return Vec::new();
    }
    // SAFETY: as above.
    unsafe { std::slice::from_raw_parts(vector.pElems, count) }
        .iter()
        .copied()
        .map(i64::from)
        .collect()
}

/// Which layout the `WIA_PROP_*` access flags describe.
const fn property_shape(flags: u32) -> PropertyShape {
    if flags & WIA_PROP_LIST != 0 {
        PropertyShape::List
    } else if flags & WIA_PROP_RANGE != 0 {
        PropertyShape::Range
    } else if flags & WIA_PROP_FLAG != 0 {
        PropertyShape::Flag
    } else {
        PropertyShape::Plain
    }
}

/// Read what `propid` may be set to on `storage`, and how.
///
/// [`None`] when the driver does not expose the property or answers with a
/// non-integer variant. Both mean "no set to offer", which the caller turns
/// into its own documented fallback rather than into an empty picker.
///
/// A diagnostic that asks every item for every format is the long version of this and
/// prints every shape; this is the same read narrowed to the integer
/// properties the crate actually drives.
fn read_int_attribute(storage: &IWiaPropertyStorage, propid: u32) -> Option<IntAttribute> {
    let spec = PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid },
    };
    let mut flags: u32 = 0;
    let mut variant = PROPVARIANT::default();

    // SAFETY: one spec in, one flag word and one variant out, matching the
    // count passed. Both out-parameters are zeroed beforehand.
    unsafe { storage.GetPropertyAttributes(1, &raw const spec, &raw mut flags, &raw mut variant) }.ok()?;

    // SAFETY: the union is read only through the arm its `vt` tag selects, and
    // every value is copied out before the variant is cleared below.
    let elems = unsafe {
        let inner = &variant.Anonymous.Anonymous;
        let tag = inner.vt;
        if tag == VT_VECTOR | VT_I4 {
            copy_i32s(&inner.Anonymous.cal)
        } else if tag == VT_VECTOR | VT_UI4 {
            copy_u32s(&inner.Anonymous.caul)
        } else if tag == VT_I4 {
            vec![i64::from(inner.Anonymous.lVal)]
        } else if tag == VT_UI4 {
            vec![i64::from(inner.Anonymous.ulVal)]
        } else {
            Vec::new()
        }
    };

    // SAFETY: `variant` was populated by `GetPropertyAttributes`, owns
    // whatever it allocated, and is not used again.
    unsafe {
        drop(PropVariantClear(&raw mut variant));
    }

    Some(IntAttribute {
        shape: property_shape(flags),
        elems,
    })
}

/// The resolutions this transfer item will actually accept.
///
/// [`None`] when the item's driver describes no set — not an empty list, so
/// the caller can tell "this item accepts nothing" (which no scanner means)
/// from "this driver did not say" (which several do).
fn item_resolutions(storage: &IWiaPropertyStorage) -> Option<Vec<u32>> {
    let attribute = read_int_attribute(storage, WIA_IPS_XRES)?;
    let resolutions = resolutions_from_attribute(attribute.shape, &attribute.elems);
    (!resolutions.is_empty()).then_some(resolutions)
}

/// The color modes this transfer item will actually accept, in the
/// `Lineart` / `Gray` / `Color` order the SANE side uses.
///
/// [`None`] on the same terms as [`item_resolutions`].
fn item_modes(storage: &IWiaPropertyStorage) -> Option<Vec<String>> {
    let attribute = read_int_attribute(storage, WIA_IPA_DATATYPE)?;
    let modes = modes_from_attribute(attribute.shape, &attribute.elems);
    (!modes.is_empty()).then_some(modes)
}

/// Create the WIA 2.0 device manager.
fn device_manager() -> Result<IWiaDevMgr2, WiaError> {
    // SAFETY: standard COM activation of a documented CLSID.
    unsafe { CoCreateInstance(&WiaDevMgr2, None, CLSCTX_LOCAL_SERVER) }
        .map_err(|err| WiaError::DeviceManager { detail: err.message() })
}

/// Every scanner WIA knows about.
///
/// Includes devices that are registered but not reachable — WIA remembers every
/// scanner a machine has seen. They are listed rather than filtered because
/// probing each one costs a `CreateDevice` call that blocks on network devices;
/// [`capabilities`] reports [`WiaError::DeviceOffline`] for them, which is a
/// state the operator can fix.
pub(crate) fn list_devices() -> Result<Vec<WiaDevice>, WiaError> {
    let _com = ComGuard::new()?;
    let manager = device_manager()?;

    // `WIA_DEVINFO_ENUM_ALL` rather than `_LOCAL`: a practice's scanners are
    // frequently networked multifunction devices, and enumerating only locally
    // attached ones hides them. Verified during bring-up — passing `0` here
    // returned one device on a machine with five.
    let flags = WIA_DEVINFO_ENUM_ALL.cast_signed();
    // SAFETY: `flags` is a documented enumeration constant and the returned
    // enumerator is owned by us.
    let enumerator =
        unsafe { manager.EnumDeviceInfo(flags) }.map_err(|err| driver_error(&err))?;

    let mut devices = Vec::new();
    loop {
        let mut storage: Option<IWiaPropertyStorage> = None;
        let mut fetched: u32 = 0;

        // SAFETY: asks for exactly one item into one slot, and reports how many
        // it actually produced; zero means the enumeration is finished.
        let step = unsafe { enumerator.Next(1, &raw mut storage, &raw mut fetched) };
        if step.is_err() || fetched == 0 {
            break;
        }
        let Some(storage) = storage else {
            break;
        };

        // A device with no id cannot be re-opened, so it is not offered.
        let Some(id) = read_string(&storage, WIA_DIP_DEV_ID) else {
            continue;
        };
        devices.push(WiaDevice {
            id,
            name: read_string(&storage, WIA_DIP_DEV_NAME).unwrap_or_default(),
            manufacturer: read_string(&storage, WIA_DIP_VEND_DESC).unwrap_or_default(),
            description: read_string(&storage, WIA_DIP_DEV_DESC).unwrap_or_default(),
        });
    }

    if devices.is_empty() {
        return Err(WiaError::NoDevices);
    }
    log::info!("wia: found {} device(s)", devices.len());
    Ok(devices)
}

/// Open a device by its WIA id.
fn open_device(device_id: &str) -> Result<IWiaItem2, WiaError> {
    let manager = device_manager()?;
    let id = BSTR::from(device_id);

    // SAFETY: `0` is the documented default flag; the BSTR outlives the call.
    unsafe { manager.CreateDevice(0, &id) }.map_err(|err| {
        if err.code().0 == WIA_ERROR_OFFLINE {
            WiaError::DeviceOffline
        } else {
            driver_error(&err)
        }
    })
}

/// What `device_id` can be asked to do.
pub(crate) fn capabilities(device_id: &str) -> Result<WiaCapabilities, WiaError> {
    let _com = ComGuard::new()?;
    let device = open_device(device_id)?;

    let storage: IWiaPropertyStorage = device
        .cast()
        .map_err(|err| driver_error(&err))?;

    // Paper sources are derived from the handling bitmask rather than named by
    // the device, so the strings are ours — chosen to match the vocabulary the
    // SANE backend uses for the same concepts, so a caller can treat the two
    // alike.
    let handling = read_u32(&storage, WIA_DPS_DOCUMENT_HANDLING_CAPABILITIES).unwrap_or(0);
    let mut sources = Vec::new();
    if handling & CAP_FLATBED != 0 {
        sources.push("Flatbed".to_owned());
    }
    if handling & CAP_FEEDER != 0 {
        sources.push("ADF Front".to_owned());
    }
    if handling & CAP_DUPLEX != 0 {
        sources.push("ADF Duplex".to_owned());
    }

    // Log the child tree at debug level. Kept because supporting unfamiliar
    // scanners means knowing how each driver models itself, and this is the
    // cheapest way to see it — enumeration moves no paper.
    //
    // The ES-400 exposes exactly one child, `Feeder`, carrying both sides; a
    // duplex pass is selected on that item rather than by picking a separate
    // back item. Do not assume every driver agrees — a Brother MFC-L2820DW
    // exposes `Flatbed`, `Feeder` and `Auto`.
    //
    // Each item's resolution list is logged with it, because that is the
    // evidence for the per-item question this function cannot answer alone:
    // whether the items disagree. Measured 2026-09-09 they do not (both
    // Brother items say 100/200/300), but the `Auto` item on both devices
    // exposes no list at all.
    log_item_tree(&device);

    let optical_dpi = read_u32(&storage, WIA_DPS_OPTICAL_XRES).unwrap_or(0);
    let ceiling = if optical_dpi == 0 { ASSUMED_MAX_DPI } else { optical_dpi };
    let assumed_ladder = || -> Vec<u32> { RESOLUTION_LADDER.into_iter().filter(|dpi| *dpi <= ceiling).collect() };

    // **The item, not the device.** These two property stores disagree, and
    // the item is the one a transfer is configured against: an ES-500W's
    // device storage advertises 75/100/150/200/300/400/600 dpi while its
    // `Feeder` item accepts 100 and 300, and a scan at 200 dpi died with
    // "properties 6147 = 200 and 6148 = 200: The parameter is incorrect"
    // once the operator had already loaded the paper.
    //
    // `transfer_item` is the same function `acquire` uses to pick what it
    // transfers from, so what is offered here and what is accepted there are
    // the same item by construction.
    let item_storage = transfer_item(&device)
        .ok()
        .and_then(|item| item.cast::<IWiaPropertyStorage>().ok());
    let (resolutions, modes) = item_storage.as_ref().map_or_else(
        || (assumed_ladder(), standard_modes()),
        |item| {
            (
                item_resolutions(item).unwrap_or_else(assumed_ladder),
                item_modes(item).unwrap_or_else(standard_modes),
            )
        },
    );

    Ok(WiaCapabilities {
        sources,
        modes,
        resolutions,
        optical_dpi,
    })
}

/// The WIA-standard three color modes, offered when an item advertises no
/// list of its own.
///
/// Every scanner measured so far advertises exactly these, so the fallback is
/// the same answer rather than a wider one; it exists for the items that
/// expose nothing (an `Auto` item on both bring-up devices).
fn standard_modes() -> Vec<String> {
    vec!["Lineart".to_owned(), "Gray".to_owned(), "Color".to_owned()]
}

/// Log one line per child item: its name, type, paper handling and the
/// resolutions it advertises.
///
/// Diagnostic only, and it moves no paper — property enumeration is the whole
/// of it. Split out of [`capabilities`] so that function reads as the three
/// decisions it makes rather than as a walk.
fn log_item_tree(device: &IWiaItem2) {
    // SAFETY: `None` enumerates every child category; the enumerator and each
    // item it yields are owned here and dropped at the end of the loop.
    let Ok(children) = (unsafe { device.EnumChildItems(None) }) else {
        return;
    };
    loop {
        let mut child: Option<IWiaItem2> = None;
        let mut fetched: u32 = 0;
        // SAFETY: one item into one slot; zero fetched ends the walk.
        let step = unsafe { children.Next(1, &raw mut child, &raw mut fetched) };
        if step.is_err() || fetched == 0 {
            break;
        }
        let Some(child) = child else { break };
        // SAFETY: `child` is a live interface from the enumerator.
        let kind = unsafe { child.GetItemType() }.unwrap_or(0);
        let child_storage: Option<IWiaPropertyStorage> = child.cast().ok();
        let (name, full) = child_storage.as_ref().map_or((None, None), |st| {
            (
                read_string(st, WIA_IPA_ITEM_NAME),
                read_string(st, WIA_IPA_FULL_ITEM_NAME),
            )
        });
        let handling = child_storage
            .as_ref()
            .and_then(|st| read_u32(st, WIA_DPS_DOCUMENT_HANDLING_SELECT));
        let resolutions = child_storage.as_ref().and_then(item_resolutions);
        let modes = child_storage.as_ref().and_then(item_modes);
        log::debug!(
            "wia: child item name={name:?} full={full:?} type=0x{kind:04x} \
             handling={handling:?} resolutions={resolutions:?} modes={modes:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Acquisition
// ---------------------------------------------------------------------------

/// `TYMED_FILE` — each stream receives one complete image file.
///
/// The standard OLE `TYMED` value, which the WIA bindings do not re-export.
/// This is the WIA 2.0 transfer model: `IWiaTransfer::Download` writes a whole
/// encoded image into each stream `GetNextStream` hands it. `TYMED_CALLBACK`
/// (128) is the WIA 1.0 raw-band model and this device rejects it outright —
/// the ES-400 reports `2` as its own default.
const TYMED_FILE: i32 = 2;

/// Ceiling on the **encoded** bytes one acquisition may accumulate.
///
/// Counted after the PNG transcode, so it bounds what a batch actually holds
/// rather than the uncompressed originals, which are dropped a page at a time.
/// It remains a backstop: a runaway feeder should fail with a clear message
/// rather than exhaust memory mid-scan.
const MAX_BATCH_BYTES: usize = 1_500_000_000;

/// `WIA_ERROR_PAPER_JAM`.
const WIA_ERROR_PAPER_JAM: i32 = 0x8021_0002_u32.cast_signed();
/// `WIA_ERROR_PAPER_EMPTY`.
const WIA_ERROR_PAPER_EMPTY: i32 = 0x8021_0003_u32.cast_signed();
/// `WIA_ERROR_BUSY`.
const WIA_ERROR_BUSY: i32 = 0x8021_0006_u32.cast_signed();

/// Turn a WIA `HRESULT` into the most actionable error available.
///
/// The paper states matter most: an empty feeder and a jam need two different
/// things done about them, and neither is a malfunction.
fn classify(err: &windows::core::Error) -> WiaError {
    match err.code().0 {
        WIA_ERROR_PAPER_EMPTY => WiaError::PaperEmpty,
        WIA_ERROR_PAPER_JAM => WiaError::PaperJam,
        WIA_ERROR_OFFLINE => WiaError::DeviceOffline,
        WIA_ERROR_BUSY => WiaError::Busy,
        _ => driver_error(err),
    }
}

/// A driver failure with no better name, as text that always says something.
///
/// The code goes with the message: some drivers answer with a code Windows
/// has no text for, and "the scanner driver reported an error:" followed by
/// nothing helps nobody.
fn driver_error(err: &windows::core::Error) -> WiaError {
    let (code, message) = (err.code().0, err.message());
    WiaError::Driver {
        detail: driver_detail(code, &message),
    }
}

/// `E_FAIL`: the driver failed and named no reason.
const E_FAIL_CODE: i32 = 0x8000_4005_u32.cast_signed();

/// The text for a driver failure with code `code` and Windows' `message` for it.
///
/// `E_FAIL` gets words of its own. Windows calls it "Unspecified error", which
/// tells an operator nothing, and it is what some drivers answer for a jam in
/// place of `WIA_ERROR_PAPER_JAM` (the Epson ES-500W does, for a jammed card).
/// It is not reported as a jam, because it is not only that; the feeder is the
/// first thing to look at.
fn driver_detail(code: i32, message: &str) -> String {
    if code == E_FAIL_CODE {
        return format!(
            "the driver gave no reason (code {code:#010X}). Check the feeder for a jam or a misfed page, then try again"
        );
    }
    if message.trim().is_empty() {
        format!("code {code:#010X}")
    } else {
        format!("{message} (code {code:#010X})")
    }
}

#[cfg(test)]
mod driver_detail_tests {
    use super::{
        E_FAIL_CODE,
        driver_detail,
    };

    #[test]
    fn an_unspecified_failure_points_at_the_feeder() {
        let detail = driver_detail(E_FAIL_CODE, "Unspecified error");
        assert!(detail.contains("jam"), "{detail}");
        assert!(detail.contains("0x80004005"), "{detail}");
        assert!(!detail.contains("Unspecified"), "{detail}");
    }

    #[test]
    fn any_other_failure_keeps_windows_text_and_the_code() {
        assert_eq!(driver_detail(5, "Access is denied."), "Access is denied. (code 0x00000005)");
        assert_eq!(driver_detail(5, " "), "code 0x00000005");
    }
}

/// Write one `VT_I4` property.
///
/// Only integer properties are ever written. A `VT_CLSID` or string
/// PROPVARIANT owns heap memory and has to be allocated with `CoTaskMemAlloc`
/// for `PropVariantClear` to release it correctly; `VT_I4` owns nothing, so
/// this path has no cleanup hazard at all. The one property that would need a
/// GUID — the output format — is *read* instead of written, see [`acquire`].
fn write_i32(storage: &IWiaPropertyStorage, propid: u32, value: i32) -> Result<(), WiaError> {
    let spec = PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid },
    };
    let mut variant = PROPVARIANT::default();

    // SAFETY: `variant` is zeroed; only the VT_I4 arm is written, and the tag
    // is set to match it.
    unsafe {
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = value;
    }

    // SAFETY: one spec and one variant, matching the count passed. The variant
    // holds no owned memory, so it needs no clearing afterwards.
    unsafe { storage.WriteMultiple(1, &raw const spec, &raw const variant, WIA_IPA_FIRST) }.map_err(
        |err| match classify(&err) {
            // Name the property. A bare "the parameter is incorrect" from a
            // driver is unactionable when six properties are being set.
            WiaError::Driver { detail } => WiaError::Driver {
                detail: format!("property {propid} = {value}: {detail}"),
            },
            other => other,
        },
    )
}

/// Read one property as a GUID, or [`None`] when absent or not a CLSID.
fn read_guid(storage: &IWiaPropertyStorage, propid: u32) -> Option<GUID> {
    let spec = PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid },
    };
    let mut variant = PROPVARIANT::default();

    // SAFETY: one spec in, one variant out, matching the count passed.
    let read = unsafe { storage.ReadMultiple(1, &raw const spec, &raw mut variant) };
    if read.is_err() {
        return None;
    }

    // SAFETY: the union is read only through the arm its `vt` tag selects, and
    // the pointer is copied out before the variant is cleared below.
    let guid = unsafe {
        let inner = &variant.Anonymous.Anonymous;
        if inner.vt == VT_CLSID {
            inner.Anonymous.puuid.as_ref().copied()
        } else {
            None
        }
    };

    // SAFETY: `variant` was populated by `ReadMultiple` and is not used again;
    // this releases the GUID allocation the arm above pointed at.
    unsafe {
        drop(PropVariantClear(&raw mut variant));
    }
    guid
}

/// Write two `i32` properties in **one** call.
///
/// Used for the resolution pair, where `WIA_IPS_XRES` and `WIA_IPS_YRES` must
/// agree: writing them one after the other asks the device to accept a moment
/// where they do not, and sending both together never creates that state.
///
/// **This was written to explain a failure it turned out not to cause.** An
/// ES-500W refusing `XRES = 200` with "the parameter is incorrect" looked like
/// exactly that intermediate-state problem; the paired write was refused in
/// precisely the same way, and enumerating the item's attributes showed the
/// real reason — its ADF advertises only **100 and 300 dpi**, so 200 was never
/// going to be accepted however it was written. Kept because writing a
/// dependent pair atomically is still the correct shape, with a sequential
/// fallback for drivers that refuse a two-property write.
fn write_i32_pair(storage: &IWiaPropertyStorage, first: (u32, i32), second: (u32, i32)) -> Result<(), WiaError> {
    let specs = [
        PROPSPEC {
            ulKind: PRSPEC_PROPID,
            Anonymous: PROPSPEC_0 { propid: first.0 },
        },
        PROPSPEC {
            ulKind: PRSPEC_PROPID,
            Anonymous: PROPSPEC_0 { propid: second.0 },
        },
    ];

    let mut one = PROPVARIANT::default();
    let mut two = PROPVARIANT::default();
    // SAFETY: both variants are zeroed; only the VT_I4 arm is written in each
    // and the tag is set to match. Neither holds owned memory.
    unsafe {
        let inner = &mut one.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = first.1;
        let inner = &mut two.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = second.1;
    }
    let variants = [one, two];

    // SAFETY: two specs and two variants, matching the count passed. Both
    // arrays outlive the call and neither variant owns heap memory.
    unsafe { storage.WriteMultiple(2, specs.as_ptr(), variants.as_ptr(), WIA_IPA_FIRST) }.map_err(|err| match classify(
        &err,
    ) {
        WiaError::Driver { detail } => WiaError::Driver {
            detail: format!(
                "properties {} = {} and {} = {}: {detail}",
                first.0, first.1, second.0, second.1
            ),
        },
        other => other,
    })
}

/// Write a `GUID`-valued property (`VT_CLSID`).
///
/// **The `GUID` must live in `CoTaskMemAlloc` memory**, not on the stack. A
/// `VT_CLSID` variant owns its pointee by COM convention, and the property
/// store frees it through `CoTaskMemFree`; handing it a borrowed pointer
/// corrupts the heap, which is exactly what an earlier attempt at this did
/// (`STATUS_HEAP_CORRUPTION`, before a single page moved). The allocation is
/// released by [`PropVariantClear`] below, so it is owned for the whole call
/// and freed exactly once.
fn write_guid(storage: &IWiaPropertyStorage, propid: u32, value: GUID) -> Result<(), WiaError> {
    let spec = PROPSPEC {
        ulKind: PRSPEC_PROPID,
        Anonymous: PROPSPEC_0 { propid },
    };

    // SAFETY: a single `GUID` is requested and the returned block is checked
    // for null before anything is written through it.
    let owned: *mut GUID = unsafe { CoTaskMemAlloc(size_of::<GUID>()) }.cast();
    if owned.is_null() {
        return Err(WiaError::Driver {
            detail: "out of memory building a format request".to_owned(),
        });
    }
    // SAFETY: `owned` is a fresh, correctly sized, non-null allocation.
    unsafe { owned.write(value) };

    let mut variant = PROPVARIANT::default();
    // SAFETY: `variant` is zeroed; only the VT_CLSID arm is written and the
    // tag is set to match it. The variant now owns `owned`.
    unsafe {
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_CLSID;
        inner.Anonymous.puuid = owned;
    }

    // SAFETY: one spec and one variant, matching the count passed.
    let result = unsafe { storage.WriteMultiple(1, &raw const spec, &raw const variant, WIA_IPA_FIRST) };

    // SAFETY: the variant owns exactly one `CoTaskMemAlloc` block, which this
    // frees. Called on every path, success or failure.
    unsafe { PropVariantClear(&raw mut variant) }.ok();

    result.map_err(|err| match classify(&err) {
        WiaError::Driver { detail } => WiaError::Driver {
            detail: format!("property {propid} = a format GUID: {detail}"),
        },
        other => other,
    })
}

/// Transfer formats worth asking for, best first, with the media type each
/// produces.
///
/// **Lossless first, deliberately.** PNG moves a fraction of the bytes of an
/// uncompressed bitmap while still being exactly what the sensor produced, so
/// it costs nothing but the device's CPU. JPEG is last because it is a lossy
/// encode this crate does not choose the settings for and cannot describe
/// honestly downstream: the operator has not seen the page yet, and any later
/// rotation would re-encode it a second time. It is still far better than
/// moving 35 MB a page over Wi-Fi, so it is offered rather than refused.
const PREFERRED_FORMATS: [(GUID, &str); 4] = [
    (WiaImgFmt_PNG, "PNG"),
    // **`EXIF` is how these drivers spell JPEG.** Enumerating the property's
    // legal values on an ES-500W and a Brother MFC-L2820DW returned
    // `BMP, TIFF, EXIF` on every item — `WiaImgFmt_JPEG` is refused outright,
    // while `WiaImgFmt_EXIF` is JFIF-plus-APP1 and decodes as ordinary JPEG.
    // Asking only for `JPEG` therefore looks exactly like a device with no
    // compressed transfer at all, which is the wrong conclusion to draw.
    (WiaImgFmt_EXIF, "EXIF/JPEG"),
    (WiaImgFmt_JPEG, "JPEG"),
    // Never reached in preference order — every device that refuses the two
    // above keeps BMP anyway. It exists so `WIA_TRANSFER_FORMAT=bmpwrite` can
    // write back the format the device already reports: if *that* is refused
    // too, the fault is in this crate's `VT_CLSID` write and not in the
    // driver, which is a distinction worth being able to settle in one run.
    (WiaImgFmt_BMP, "BMPWRITE"),
];

/// Ask the device to hand pages over already compressed.
///
/// Without this the item keeps its default, which on every scanner measured so
/// far is uncompressed BMP: a 300 dpi page is ~35 MB, and on an ES-500W over
/// Wi-Fi the transfer was 97% of a 24-page batch's wall time. Setting the
/// format moves that work onto the device, where it is nearly free.
///
/// Each candidate is written and then **read back**, because a driver may
/// accept a property write and ignore it — the same trap the data-type
/// readback above exists for. A device that refuses everything simply keeps
/// its default and still scans.
///
/// **Opt-in, and on Epson's USB driver it is a known crash.** Nothing is
/// negotiated unless `WIA_TRANSFER_FORMAT` names a candidate (`png`,
/// `exif`, `jpeg`; `bmp` also means "leave it"). Two measurements decided
/// that. On an ES-500W over WSD, EXIF/JPEG transfer moved 16x fewer bytes
/// and saved 8% of the wall time — the scanner, not the link, was the
/// bottleneck, so there was little to gain. And on an ES-400 over USB, whose
/// Epson driver advertises and accepts `WiaImgFmt_JPEG`, the negotiated path
/// **reproducibly kills the driver host**: measured 2026-09-10 with a
/// controlled trio on the same four sheets, BMP at 300 dpi and BMP at 200 dpi
/// each scanned all four, and JPEG at 300 dpi failed within six seconds with
/// "the remote procedure call failed", leaving the scanner needing a hard
/// reset. The resolution was never the trigger. A transfer format is
/// therefore never switched on by default; a driver has to be seen to
/// survive it first.
fn negotiate_transfer_format(storage: &IWiaPropertyStorage) -> Option<&'static str> {
    let requested = std::env::var("WIA_TRANSFER_FORMAT").unwrap_or_default();
    let wanted = requested.trim().to_ascii_lowercase();
    if wanted.is_empty() || wanted == "bmp" {
        log::debug!("wia: transfer format left at the device default (negotiation is opt-in)");
        return None;
    }

    for (guid, name) in PREFERRED_FORMATS {
        let named = name.eq_ignore_ascii_case(&wanted);
        // The BMP entry is a self-test, never a preference: reaching it by
        // fallthrough would "negotiate" the default the device already had and
        // say so in the log, which reads like a success and is not one.
        if name == "BMPWRITE" && !named {
            continue;
        }
        if !wanted.is_empty() && !named {
            continue;
        }
        if let Err(err) = write_guid(storage, WIA_IPA_FORMAT, guid) {
            log::info!("wia: device refused the {name} transfer format: {err}");
            continue;
        }
        if read_guid(storage, WIA_IPA_FORMAT) == Some(guid) {
            log::info!("wia: transfer format negotiated to {name}");
            return Some(name);
        }
        log::debug!("wia: device accepted the {name} write but kept another format");
    }
    None
}

/// Which decoder to use for what the device produces.
///
/// Only formats this build can actually decode are accepted; anything else is
/// refused rather than guessed at, because mislabelled image bytes are worse
/// than a clear refusal.
fn source_format(format: GUID) -> Result<image::ImageFormat, WiaError> {
    if format == WiaImgFmt_BMP {
        Ok(image::ImageFormat::Bmp)
    } else if format == WiaImgFmt_PNG {
        Ok(image::ImageFormat::Png)
    } else if format == WiaImgFmt_JPEG || format == WiaImgFmt_EXIF {
        // EXIF is JFIF with an APP1 block; the JPEG decoder reads it.
        Ok(image::ImageFormat::Jpeg)
    } else {
        Err(WiaError::UnsupportedFormat)
    }
}

/// Transcode one captured page to PNG.
///
/// Done per page inside the transfer loop so the uncompressed original is
/// dropped as soon as it is converted, rather than a whole batch of them being
/// held at once.
fn to_png(raw: &[u8], from: image::ImageFormat, want_gray: bool) -> Result<Vec<u8>, WiaError> {
    let decoded = image::load_from_memory_with_format(raw, from).map_err(|err| WiaError::Transcode {
        detail: err.to_string(),
    })?;
    // Measured 2026-09-08 on an ES-500W over WSD: a "Gray" request came back
    // as 32-bit color, 35 MB raw and 20 MB as PNG — four times the bytes a
    // gray page needs, and four times the encode, decode and crop time
    // downstream. So a gray request is honored here whatever the driver
    // sent: converting is cheap, and everything after this point shrinks.
    let color = decoded.color();
    let decoded = if want_gray && color.has_color() {
        image::DynamicImage::ImageLuma8(decoded.to_luma8())
    } else {
        decoded
    };
    log::info!(
        "wia: transcode {}x{} arrived as {color:?}, encoding as {:?}",
        decoded.width(),
        decoded.height(),
        decoded.color()
    );
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|err| WiaError::Transcode {
            detail: err.to_string(),
        })?;
    Ok(png)
}

/// The child item that can actually transfer an image.
fn transfer_item(device: &IWiaItem2) -> Result<IWiaItem2, WiaError> {
    // SAFETY: `None` enumerates every child category.
    let items = unsafe { device.EnumChildItems(None) }.map_err(|err| classify(&err))?;

    loop {
        let mut item: Option<IWiaItem2> = None;
        let mut fetched: u32 = 0;

        // SAFETY: asks for one item into one slot and is told how many it
        // produced; zero ends the enumeration.
        let step = unsafe { items.Next(1, &raw mut item, &raw mut fetched) };
        if step.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = item else {
            break;
        };

        // SAFETY: `item` is a live interface from the enumerator.
        let kind = unsafe { item.GetItemType() }.unwrap_or(0);
        if kind & WiaItemTypeTransfer.cast_signed() != 0 {
            return Ok(item);
        }
    }

    Err(WiaError::Driver {
        detail: "the scanner exposed no transferable item".to_owned(),
    })
}

/// The streams one transfer pass handed out.
///
/// `#[implement]` requires a COM object to be `Send + Sync`, because COM may
/// call it from, or release it on, another thread; an `IStream` is neither by
/// default.
struct PassStreams(Vec<IStream>);

// SAFETY: every stream in here comes from `SHCreateMemStream`, an in-process
// memory stream with no thread affinity, and is only reached through the
// `Mutex` in `TransferSink`, so no two threads touch one at once. The reference
// counting an `IStream` clone or drop performs is atomic.
unsafe impl Send for PassStreams {}

/// Collects the streams WIA asks for during a transfer.
///
/// WIA calls [`Self::GetNextStream`] once per side and writes the image into
/// whatever stream it is handed. Memory streams are used so a scan never
/// touches the filesystem — the same guarantee the SANE backend gets from a
/// tmpfs scratch directory, but without needing one.
#[implement(IWiaTransferCallback)]
struct TransferSink {
    /// Streams handed out, in the order WIA asked for them, which is feed
    /// order — front side first on a duplex pass.
    streams: Arc<Mutex<PassStreams>>,
    /// The caller's request to stop, looked at every time WIA calls back.
    cancel: crate::backend::CancelToken,
    /// The transfer this sink is serving, so a cancel can be passed on to it.
    transfer: SinkTransfer,
}

/// The transfer a [`TransferSink`] belongs to.
struct SinkTransfer(IWiaTransfer);

// SAFETY: the interface is only ever called from `TransferSink`'s callbacks,
// which WIA makes on the apartment thread that called `Download` and that
// created the interface. It is never handed to another thread.
unsafe impl Send for SinkTransfer {}
// SAFETY: as above; nothing reaches it concurrently.
unsafe impl Sync for SinkTransfer {}

impl TransferSink_Impl {
    /// When the caller has asked to stop: tell the driver, once per callback
    /// it makes, and answer the callback with a failure so that it stops too.
    fn stop_if_cancelled(&self) -> windows::core::Result<()> {
        if !self.cancel.is_cancelled() {
            return Ok(());
        }
        // SAFETY: called on the transfer's own thread, from inside its
        // `Download`; `Cancel` exists for exactly this.
        if let Err(err) = unsafe { self.transfer.0.Cancel() } {
            log::debug!("wia: IWiaTransfer::Cancel answered {err}");
        }
        Err(windows::core::Error::from(E_ABORT))
    }
}

impl IWiaTransferCallback_Impl for TransferSink_Impl {
    fn TransferCallback(&self, _lflags: i32, params: *const WiaTransferParams) -> windows::core::Result<()> {
        // Progress only, and the one place a cancel can reach the driver. At
        // trace level each call is logged with its message, percentage and
        // byte count (never content), which is how often a given driver calls
        // back, and so how promptly it can be cancelled, was measured.
        if log::log_enabled!(log::Level::Trace) && !params.is_null() {
            // SAFETY: WIA passes a valid structure for the length of the call;
            // the null case is excluded above.
            let progress = unsafe { &*params };
            log::trace!(
                "wia: callback message={} percent={} bytes={}",
                progress.lMessage,
                progress.lPercentComplete,
                progress.ulTransferredBytes
            );
        }
        self.stop_if_cancelled()
    }

    fn GetNextStream(&self, _lflags: i32, _item_name: &BSTR, _full_item_name: &BSTR) -> windows::core::Result<IStream> {
        self.stop_if_cancelled()?;
        // SAFETY: `None` seeds an empty stream; the shell allocates it and the
        // returned interface owns it.
        let stream = unsafe { SHCreateMemStream(None) }.ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .push(stream.clone());
        Ok(stream)
    }
}

/// Read a memory stream back into a `Vec`.
fn stream_bytes(stream: &IStream) -> Result<Vec<u8>, WiaError> {
    // SAFETY: rewinding a stream we own before reading it.
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }.map_err(|err| classify(&err))?;

    let mut out = Vec::new();
    // Heap rather than a 64 KB stack array: a scanner page is megabytes, so
    // this loop runs many times and the buffer has no business on the stack.
    let mut chunk = vec![0_u8; 64 * 1024];
    let capacity = u32::try_from(chunk.len()).unwrap_or(0);

    loop {
        let mut read: u32 = 0;
        // SAFETY: the buffer and the length passed describe the same array,
        // and `read` receives how much was actually written into it.
        let hr = unsafe { stream.Read(chunk.as_mut_ptr().cast(), capacity, Some(&raw mut read)) };
        if hr.is_err() || read == 0 {
            break;
        }
        let Some(filled) = usize::try_from(read).ok().and_then(|n| chunk.get(..n)) else {
            break;
        };
        out.extend_from_slice(filled);
    }
    Ok(out)
}

/// Run one acquisition.
pub(crate) fn acquire(
    request: &crate::wia::WiaRequest,
    cancel: &crate::backend::CancelToken,
) -> Result<Vec<crate::wia::WiaPage>, WiaError> {
    // Stage timings, logged at the end. Durations only — never content.
    // Device open in particular is where a WIA driver loads and talks to
    // the hardware, and it has been measured at several seconds on this
    // hardware; without these numbers a slow scan cannot be attributed.
    let started = std::time::Instant::now();
    let _com = ComGuard::new()?;
    let com_ms = started.elapsed().as_millis();
    let device = open_device(&request.device_id)?;
    let open_ms = started.elapsed().as_millis().saturating_sub(com_ms);

    // Device level: which paper path, and how many pages to take.
    let device_storage: IWiaPropertyStorage = device.cast().map_err(|err| classify(&err))?;
    // The same property id (3088) exists on both objects and means different
    // things, which is why writing the device's value to the item is rejected:
    //
    //   * on the **device** it picks the paper *path* — feeder or flatbed;
    //   * on the **item**, which already *is* the feeder, it picks which *sides* to capture —
    //     `DUPLEX`, `FRONT_ONLY`, `BACK_ONLY`.
    //
    // `FEEDER | DUPLEX` on the item is therefore meaningless, and the ES-400
    // rejected it while its item sat at `FRONT_ONLY` — which is exactly why a
    // duplex request kept coming back with one side.
    write_i32(&device_storage, WIA_DPS_DOCUMENT_HANDLING_SELECT, FEEDER.cast_signed())?;

    // Item level: how to capture.
    let item = transfer_item(&device)?;
    let item_storage: IWiaPropertyStorage = item.cast().map_err(|err| classify(&err))?;

    // Set explicitly rather than relied on: this is the property that decides
    // whether `Download` produces whole image files in our streams.
    write_i32(&item_storage, WIA_IPA_TYMED, TYMED_FILE)?;

    // `0` means "every page in the feeder" — the feeder running out is the
    // normal way a batch ends, exactly as on the SANE side.
    //
    // **This belongs on the item, not the device.** The prefix says which:
    // `WIA_DPS_*` are device properties, `WIA_IPS_*` and `WIA_IPA_*` are item
    // properties. Writing an item property to device storage does not fail —
    // it silently does nothing, and the item's default of a single page then
    // applies. That is exactly what made a duplex request return one side.
    write_i32(&item_storage, WIA_IPS_PAGES, 0)?;

    let dpi = i32::try_from(request.resolution).unwrap_or(300);
    // Together, never one then the other — see `write_i32_pair`. The
    // sequential fallback is for a driver that refuses a two-property write;
    // it only works when the new value happens to agree with the old one, so
    // the pair is tried first, and its error is the one worth reporting.
    if let Err(pair_err) = write_i32_pair(&item_storage, (WIA_IPS_XRES, dpi), (WIA_IPS_YRES, dpi)) {
        log::debug!("wia: paired resolution write refused ({pair_err}); trying one at a time");
        write_i32(&item_storage, WIA_IPS_XRES, dpi).map_err(|_| pair_err)?;
        write_i32(&item_storage, WIA_IPS_YRES, dpi)?;
    }
    // The readback is the driver's answer to the write, and the chart files a
    // page at the dpi it was delivered at — so it travels with every page
    // (`WiaPage::delivered_dpi`) rather than only being logged. A driver that
    // rounds 200 to 300 says so here.
    let readback_dpi = read_u32(&item_storage, WIA_IPS_XRES);
    log::info!(
        "wia: resolution requested={dpi} readback x={readback_dpi:?} y={:?}",
        read_u32(&item_storage, WIA_IPS_YRES)
    );

    let data_type = match request.mode.to_ascii_lowercase().as_str() {
        "lineart" => WIA_DATA_THRESHOLD,
        "gray" | "grayscale" => WIA_DATA_GRAYSCALE,
        _ => WIA_DATA_COLOR,
    };
    write_i32(&item_storage, WIA_IPA_DATATYPE, data_type.cast_signed())?;
    // A driver may accept the write and scan in color regardless (the WSD
    // path does); the readback says what it will actually do.
    log::info!(
        "wia: data type requested={data_type} readback={:?} depth={:?}",
        read_u32(&item_storage, WIA_IPA_DATATYPE),
        read_u32(&item_storage, windows::Win32::Devices::ImageAcquisition::WIA_IPA_DEPTH)
    );

    // Ask for a compressed transfer, then read what the device will really
    // produce — the write is a request, the readback is the answer, and the
    // bytes have to be labelled with the answer.
    negotiate_transfer_format(&item_storage);
    let format = read_guid(&item_storage, WIA_IPA_FORMAT).ok_or(WiaError::UnsupportedFormat)?;
    let source = source_format(format)?;

    // Which sides to capture, on the item. Not fatal if a driver refuses it:
    // a simplex-only scanner has nothing to select, and the pass should still
    // produce the front rather than failing outright.
    let sides = if request.is_duplex() { DUPLEX } else { FRONT_ONLY };
    let sides_write = write_i32(&item_storage, WIA_IPS_DOCUMENT_HANDLING_SELECT, sides.cast_signed());
    log::debug!(
        "wia: sides requested={sides}; write={}; item readback={:?}; device path={:?}",
        if sides_write.is_ok() { "accepted" } else { "rejected" },
        read_u32(&item_storage, WIA_IPS_DOCUMENT_HANDLING_SELECT),
        read_u32(&device_storage, WIA_DPS_DOCUMENT_HANDLING_SELECT)
    );

    let transfer: IWiaTransfer = item.cast().map_err(|err| classify(&err))?;
    let setup_ms = started
        .elapsed()
        .as_millis()
        .saturating_sub(com_ms)
        .saturating_sub(open_ms);
    log::info!("wia: timing com_init={com_ms}ms device_open={open_ms}ms property_setup={setup_ms}ms");
    let pages = collect_pages(&transfer, cancel, source, data_type == WIA_DATA_GRAYSCALE, readback_dpi);
    log::info!("wia: timing acquire_total={}ms", started.elapsed().as_millis());
    pages
}

/// How often the cancel watcher looks at its token.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Passes a cancel on to a transfer **from another thread**, for a driver that
/// makes no callback while it scans.
///
/// The callback route ([`TransferSink_Impl::stop_if_cancelled`]) only works
/// when the driver calls back. Measured on an Epson ES-400: its driver made no
/// callback for the 32.7 s a long 600 dpi duplex sheet took, so a cancel asked
/// for at one second was only seen after the sheet had gone through. This
/// thread does not wait to be called: when the token is cancelled it resolves
/// its own reference to the transfer, in its own apartment, and calls
/// `IWiaTransfer::Cancel` while the scanning thread is still inside
/// `Download`.
///
/// Dropping the watch stops the thread and waits for it.
struct CancelWatch {
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CancelWatch {
    /// Start watching `cancel` for `transfer`. A watch that cannot be set up
    /// is logged and skipped: the callback route still applies.
    fn start(transfer: &IWiaTransfer, cancel: &crate::backend::CancelToken) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let agile = match windows::core::AgileReference::new(transfer) {
            Ok(agile) => agile,
            Err(err) => {
                log::debug!("wia: no cross-thread cancel for this transfer: {err}");
                return Self { done, thread: None };
            }
        };
        let (cancel, finished) = (cancel.clone(), Arc::clone(&done));
        let thread = std::thread::Builder::new()
            .name("paperpath-wia-cancel".to_owned())
            .spawn(move || {
                while !finished.load(Ordering::SeqCst) {
                    if cancel.is_cancelled() {
                        // Declared first, so it is dropped after the interface.
                        let Ok(_com) = ComGuard::new() else {
                            return;
                        };
                        match agile.resolve() {
                            // SAFETY: a live interface resolved for this
                            // apartment; `Cancel` takes no arguments.
                            Ok(transfer) => match unsafe { transfer.Cancel() } {
                                Ok(()) => log::info!("wia: cancel passed to the driver from the watcher"),
                                Err(err) => log::debug!("wia: the watcher's cancel answered {err}"),
                            },
                            Err(err) => log::debug!("wia: the watcher could not reach the transfer: {err}"),
                        }
                        return;
                    }
                    std::thread::sleep(CANCEL_POLL);
                }
            })
            .ok();
        Self { done, thread }
    }
}

impl Drop for CancelWatch {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            // A watcher that panicked has nothing left to clean up.
            let _ = thread.join();
        }
    }
}

/// Pull every page the feeder holds, transcoding each as it arrives.
///
/// Split out of [`acquire`] so configuring the scan and draining it stay
/// separate concerns; the loop is the part with the interesting behaviour.
fn collect_pages(
    transfer: &IWiaTransfer,
    cancel: &crate::backend::CancelToken,
    source: image::ImageFormat,
    want_gray: bool,
    readback_dpi: Option<u32>,
) -> Result<Vec<crate::wia::WiaPage>, WiaError> {
    // Lives for the whole batch; dropped, and its thread joined, on every
    // way out of this function.
    let _watch = CancelWatch::start(transfer, cancel);
    let mut pages: Vec<crate::wia::WiaPage> = Vec::new();
    let mut total_bytes = 0_usize;
    let mut download_ms: u128 = 0;
    let mut transcode_ms: u128 = 0;
    let mut passes = 0_u32;

    loop {
        let streams = Arc::new(Mutex::new(PassStreams(Vec::new())));
        let sink: IWiaTransferCallback = TransferSink {
            streams: Arc::clone(&streams),
            cancel: cancel.clone(),
            transfer: SinkTransfer(transfer.clone()),
        }
        .into();

        // Each `Download` is one feeder pass, hardware time included. The
        // pass that finds the feeder empty is timed too: some drivers try
        // to feed and wait on the paper sensor before reporting it.
        let pass_started = std::time::Instant::now();
        // SAFETY: blocks until the transfer finishes, calling back on this
        // thread. `sink` outlives the call, and the streams it collected are
        // read immediately below.
        let download = unsafe { transfer.Download(0, &sink) };
        let pass_ms = pass_started.elapsed().as_millis();
        download_ms = download_ms.saturating_add(pass_ms);
        passes = passes.saturating_add(1);
        log::info!("wia: timing download pass {passes} = {pass_ms}ms");
        if let Err(err) = download {
            if cancel.is_cancelled() {
                log::info!("wia: transfer cancelled after {pass_ms}ms; the driver answered {err}");
                return Err(WiaError::Cancelled);
            }
            let failure = classify(&err);
            // An empty feeder is how a batch ends, not a fault — unless it
            // happened before anything was captured, which the caller needs
            // to hear about.
            if matches!(failure, WiaError::PaperEmpty) {
                break;
            }
            return Err(failure);
        }

        let guard = streams.lock().unwrap_or_else(PoisonError::into_inner);
        let collected = &guard.0;
        // Counts and byte lengths only — never page content. A scanner that
        // silently drops a side shows up here as a pass whose stream count and
        // page count disagree, which is otherwise invisible.
        log::debug!("wia: transfer pass handed out {} stream(s)", collected.len());
        let mut produced = 0_usize;
        for stream in collected.iter() {
            let bytes = stream_bytes(stream)?;
            // WIA always asks for one stream beyond the last page — that empty
            // stream is how it discovers the feeder ran out, so it is expected
            // rather than a failure.
            if bytes.is_empty() {
                log::debug!("wia: empty stream (expected once per pass, at the end)");
                continue;
            }
            let raw_len = bytes.len();
            // The driver's readback where it gave one, else the raw image's
            // own header (a BMP's `biXPelsPerMeter`), read before the PNG
            // transcode drops it.
            let delivered_dpi = readback_dpi.or_else(|| crate::dpi::header_dpi(&bytes));
            let transcode_started = std::time::Instant::now();
            let bytes = to_png(&bytes, source, want_gray)?;
            let page_ms = transcode_started.elapsed().as_millis();
            transcode_ms = transcode_ms.saturating_add(page_ms);
            log::info!(
                "wia: timing transcode {} bytes raw -> {} bytes png in {page_ms}ms",
                raw_len,
                bytes.len()
            );
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > MAX_BATCH_BYTES {
                return Err(WiaError::Driver {
                    detail: format!(
                        "this batch exceeds {} MB of uncompressed image data; \
                         scan fewer pages at once or use a lower resolution",
                        MAX_BATCH_BYTES / 1_000_000
                    ),
                });
            }
            produced = produced.saturating_add(1);
            pages.push(crate::wia::WiaPage {
                bytes,
                content_type: "image/png".to_owned(),
                delivered_dpi,
            });
        }
        drop(guard);

        // A transfer that reported success but produced nothing means the
        // feeder ran out without saying so. Stop, rather than spin forever.
        if produced == 0 {
            break;
        }
        log::debug!("wia: pass produced {produced} page(s), {} so far", pages.len());
    }

    if pages.is_empty() {
        return Err(WiaError::PaperEmpty);
    }

    // Counts and byte totals only — never page content.
    log::info!(
        "wia: captured {} page(s), {} bytes total; timing download={download_ms}ms over {passes} pass(es), transcode={transcode_ms}ms",
        pages.len(),
        pages.iter().map(|page| page.bytes.len()).sum::<usize>()
    );
    Ok(pages)
}
