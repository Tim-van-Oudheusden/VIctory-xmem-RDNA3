//! XStore as an offline console answers it: the game's own licence is
//! local and active (a full, owned game); durable add-ons default to
//! unowned unless the configuration grants them (`VICTORY_DLC_ULTIMATE`,
//! `VICTORY_DLC_VICE_CITY`, `VICTORY_OWNED_DURABLES`); what needs the
//! store service (catalog, consumables, purchase and update pages,
//! collection ids, update checks) fails with the documented store network
//! error.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};
use std::sync::{LazyLock, Mutex};

use super::xasync::{self, AsyncBlock, E_ILLEGAL_METHOD_CALL, E_INVALIDARG};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text, token,
};
use super::xpackage;
use crate::runtime;

pub(crate) const PROVIDER: Guid = Guid::new(
    0x0dd1_12ac,
    0x7c24,
    0x448c,
    [0xb9, 0x2b, 0x39, 0x60, 0xfb, 0x5b, 0xd3, 0x0c],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the 2020 order.
pub(crate) const IID_2026: Guid = Guid::new(
    0xb09d_803c,
    0x2414,
    0x4a05,
    [0x82, 0xc6, 0x66, 0xdf, 0xdc, 0x9e, 0x9a, 0x44],
);
/// The same table extended by durables licensing (0x238, 0x240).
pub(crate) const DURABLES_IID: Guid = Guid::new(
    0x2d42_fea5,
    0xe71d,
    0x4b76,
    [0x97, 0xcd, 0xc5, 0x0a, 0xfb, 0xb3, 0xae, 0x5d],
);

pub(crate) static OBJECT: Object = Object::new("store", &VTABLE);
pub(crate) const INTERFACES: &[Interface] = &[
    (PROVIDER, IID_2026, &OBJECT),
    (PROVIDER, DURABLES_IID, &OBJECT),
];

/// The documented "failed to communicate with the store network".
pub(crate) const NETWORK_ERROR: HRESULT = 0x8924_5301_u32 as i32;

type This = *const Object;
type Handle = *const c_void;

/// Contexts and product queries hold nothing (queries are always empty),
/// so their handles are fixed addresses. A licence handle says whether it
/// is valid by which address it is.
static CONTEXT: u8 = 0;
static QUERY: u8 = 0;
static VALID: u8 = 0;
static INVALID: u8 = 0;
fn handle(of: &'static u8) -> Handle {
    (of as *const u8).cast()
}

/// Identifies our calls on a block: one per result shape.
static FAILED: u8 = 0;
static QUERY_CALL: u8 = 0;
static LICENSE_CALL: u8 = 0;
static GAME_LICENSE: u8 = 0;

fn offline(block: *mut AsyncBlock, what: &str) -> HRESULT {
    tracing::info!(what, "store call: offline");
    xasync::finished(block, (&raw const FAILED).cast(), NETWORK_ERROR)
}
/// The result functions of calls that failed: their status.
extern "system" fn status(_: This, block: *mut AsyncBlock) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

extern "system" fn create_context(_: This, _user: *const c_void, out: *mut Handle) -> HRESULT {
    put(out, handle(&CONTEXT))
}
extern "system" fn close(_: This, _: Handle) {}

extern "system" fn associated_products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "associated products")
}

/// The user owns no add-ons: an empty query.
extern "system" fn entitled_products_async(
    _: This,
    _: Handle,
    _kinds: u32,
    _per_page: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished_with(
        block,
        (&raw const QUERY_CALL).cast(),
        Ok(xasync::bytes(handle(&QUERY))),
    )
}
extern "system" fn query_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::result(block, (&raw const QUERY_CALL).cast(), out)
}
/// Empty, so the callback never runs.
extern "system" fn enumerate_products(
    _: This,
    _: Handle,
    _: *mut c_void,
    _: *const c_void,
) -> HRESULT {
    S_OK
}
extern "system" fn has_more_pages(_: This, _: Handle) -> bool {
    false
}
/// There is no next page to ask for.
extern "system" fn next_page_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    xasync::finished(block, (&raw const QUERY_CALL).cast(), E_ILLEGAL_METHOD_CALL)
}

fn license_for(owned: bool, block: *mut AsyncBlock) -> HRESULT {
    let license = handle(if owned { &VALID } else { &INVALID });
    xasync::finished_with(
        block,
        (&raw const LICENSE_CALL).cast(),
        Ok(xasync::bytes(license)),
    )
}
/// Only the game's own package is installed, so only its licence is valid.
extern "system" fn license_for_package_async(
    _: This,
    _: Handle,
    package: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let ours = text(package).is_some_and(|p| p == xpackage::identifier());
    license_for(ours, block)
}

/// The store ids of the two add-ons the settings menu names: the title
/// keeps their content in the dump and shows it only behind these licence
/// queries.
pub(crate) const ULTIMATE_EDITION_ID: &str = "9PN4LLBR8RCH";
pub(crate) const VICE_CITY_PACK_ID: &str = "9PLVSSH8849X";

/// Pushes `id`, uppercased, unless the list already holds it (case ignored).
fn push_unique(ids: &mut Vec<String>, id: &str) {
    if !ids.iter().any(|owned| owned.eq_ignore_ascii_case(id)) {
        ids.push(id.to_ascii_uppercase());
    }
}

/// Parses `VICTORY_OWNED_DURABLES`: a comma- or whitespace-separated list
/// of Xbox Store durable ids. Empty values and `none`/`off`/`false`/`0`
/// grant nothing; tokens that cannot be a store id are logged and skipped.
fn parse_owned_durables(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed == "0"
    {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for token in trimmed.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        if !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
            tracing::warn!(token, "store: ignoring invalid owned durable id");
            continue;
        }
        push_unique(&mut ids, token);
    }
    ids
}

/// The durable ids the configuration grants: the two menu switches, then
/// `VICTORY_OWNED_DURABLES`. Everything else stays unowned, as before.
fn configured_durables(
    ultimate: Option<&str>,
    vice_city: Option<&str>,
    owned: Option<&str>,
) -> Vec<String> {
    let mut ids = Vec::new();
    if ultimate.is_some_and(|v| v.trim() == "1") {
        push_unique(&mut ids, ULTIMATE_EDITION_ID);
    }
    if vice_city.is_some_and(|v| v.trim() == "1") {
        push_unique(&mut ids, VICE_CITY_PACK_ID);
    }
    for id in parse_owned_durables(owned.unwrap_or_default()) {
        push_unique(&mut ids, &id);
    }
    ids
}

/// The durable store ids answered as owned, read once at the first query.
static OWNED: LazyLock<Vec<String>> = LazyLock::new(|| {
    let ids = configured_durables(
        std::env::var("VICTORY_DLC_ULTIMATE").ok().as_deref(),
        std::env::var("VICTORY_DLC_VICE_CITY").ok().as_deref(),
        std::env::var("VICTORY_OWNED_DURABLES").ok().as_deref(),
    );
    if !ids.is_empty() {
        tracing::info!(?ids, "store: configured owned durables");
    }
    ids
});

fn owned_durables() -> &'static [String] {
    &OWNED
}

fn is_durable_owned(store_id: Option<&str>, owned_ids: &[String]) -> bool {
    store_id.is_some_and(|id| owned_ids.iter().any(|owned| id.eq_ignore_ascii_case(owned)))
}

#[cfg(test)]
std::thread_local! {
    static TEST_OWNED_DURABLES: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Logs the first observation of each (store id, owned) pair at info
/// level, bounded, so a session's log shows what the title asked for;
/// repeats log at debug level.
fn log_durable_query(store_id: Option<&str>, owned: bool) {
    const MAX_LOGGED: usize = 64;
    static SEEN: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

    let display_id = store_id.unwrap_or("<null>");
    let first = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() < MAX_LOGGED
            && !seen
                .iter()
                .any(|(id, was_owned)| *was_owned == owned && id == display_id)
        {
            seen.push((display_id.to_owned(), owned));
            true
        } else {
            false
        }
    };
    if first {
        tracing::info!(store_id = display_id, owned, "store: durable license query");
    } else {
        tracing::debug!(store_id = display_id, owned, "store: durable license query");
    }
}

/// Durables are unowned unless the configuration grants their store id.
extern "system" fn license_for_durables_async(
    _: This,
    _: Handle,
    store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let id = text(store_id);
    #[cfg(test)]
    let owned = TEST_OWNED_DURABLES.with(|cell| match cell.borrow().as_deref() {
        Some(ids) => is_durable_owned(id.as_deref(), ids),
        None => is_durable_owned(id.as_deref(), owned_durables()),
    });
    #[cfg(not(test))]
    let owned = is_durable_owned(id.as_deref(), owned_durables());
    log_durable_query(id.as_deref(), owned);
    license_for(owned, block)
}
extern "system" fn license_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::result(block, (&raw const LICENSE_CALL).cast(), out)
}
extern "system" fn is_license_valid(_: This, license: Handle) -> bool {
    license == handle(&VALID)
}

/// The game licence, as the public API lays it out.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct GameLicense {
    pub sku_store_id: [u8; 18],
    pub is_active: bool,
    pub is_trial_owned_by_this_user: bool,
    pub is_disc_license: bool,
    pub is_trial: bool,
    pub trial_seconds_remaining: u32,
    pub trial_unique_id: [u8; 64],
    pub expiration: i64,
}

/// A full, active licence for the game's SKU (`<store id>/0010`, the
/// store's first SKU), not a trial, without expiry.
fn game_license() -> GameLicense {
    let mut sku = [0u8; 18];
    let id = format!("{}/0010", runtime::title().store_id);
    let len = id.len().min(sku.len() - 1);
    sku[..len].copy_from_slice(&id.as_bytes()[..len]);
    GameLicense {
        sku_store_id: sku,
        is_active: true,
        is_trial_owned_by_this_user: false,
        is_disc_license: false,
        is_trial: false,
        trial_seconds_remaining: 0,
        trial_unique_id: [0; 64],
        expiration: 0,
    }
}

extern "system" fn game_license_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    let license = xasync::bytes(game_license());
    xasync::finished_with(block, (&raw const GAME_LICENSE).cast(), Ok(license))
}
extern "system" fn game_license_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut GameLicense,
) -> HRESULT {
    xasync::result(block, (&raw const GAME_LICENSE).cast(), out)
}

extern "system" fn consumable_balance_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "consumable balance")
}
extern "system" fn report_fulfillment_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _quantity: u32,
    _tracking_id: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "consumable fulfillment")
}
/// Collections and purchase ids alike.
extern "system" fn user_id_async(
    _: This,
    _: Handle,
    _ticket: *const c_char,
    _publisher_user_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "user store id")
}
extern "system" fn size_status(_: This, block: *mut AsyncBlock, _out: *mut usize) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn string_status(
    _: This,
    block: *mut AsyncBlock,
    _: usize,
    _: *mut c_char,
) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn count_status(_: This, block: *mut AsyncBlock, _out: *mut u32) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}
extern "system" fn array_status(
    _: This,
    block: *mut AsyncBlock,
    _: u32,
    _: *mut c_void,
) -> HRESULT {
    xasync::XAsyncGetStatus(block, false)
}

extern "system" fn purchase_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    _name: *const c_char,
    _json: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "purchase page")
}
extern "system" fn product_page_ui_async(
    _: This,
    _: Handle,
    _store_id: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "product page")
}
extern "system" fn redeem_ui_async(
    _: This,
    _: Handle,
    _token: *const c_char,
    _allowed: *const *const c_char,
    _allowed_count: usize,
    _disallow_csv: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "redeem page")
}
extern "system" fn updates_async(_: This, _: Handle, block: *mut AsyncBlock) -> HRESULT {
    offline(block, "update check")
}
/// Installing updates or packages by id alike.
extern "system" fn install_async(
    _: This,
    _: Handle,
    _ids: *const *const c_char,
    _count: usize,
    block: *mut AsyncBlock,
) -> HRESULT {
    offline(block, "package download")
}

/// The game's own store id maps to its installation; nothing else is
/// installed, and any other id gets the documented E_INVALIDARG (not
/// XPackage's "could not resolve" error).
extern "system" fn package_identifier(
    _: This,
    store_id: *const c_char,
    size: usize,
    buffer: *mut u8,
) -> HRESULT {
    let title = runtime::title();
    match text(store_id) {
        Some(id) if !title.store_id.is_empty() && id == title.store_id => {
            put_string(&xpackage::identifier(), size, buffer, std::ptr::null_mut())
        }
        _ => E_INVALIDARG,
    }
}

/// Licences never change offline, so these callbacks never run.
extern "system" fn register(
    _: This,
    _: Handle,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}
extern "system" fn unregister(_: This, _: Handle, _token: u64, _wait: bool) -> bool {
    true
}

static VTABLE: Methods<92> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_context as *const (),             // 0x18
    close as *const (),                      // 0x20
    associated_products_async as *const (),  // 0x28
    query_result as *const (),               // 0x30
    missing::<7> as *const (),               // 0x38 products by id
    missing::<8> as *const (),               // 0x40
    entitled_products_async as *const (),    // 0x48
    query_result as *const (),               // 0x50
    missing::<11> as *const (),              // 0x58 product for the game
    missing::<12> as *const (),              // 0x60
    missing::<13> as *const (),              // 0x68 product for a package
    missing::<14> as *const (),              // 0x70
    enumerate_products as *const (),         // 0x78
    has_more_pages as *const (),             // 0x80
    next_page_async as *const (),            // 0x88
    query_result as *const (),               // 0x90
    close as *const (),                      // 0x98 a product query
    license_for_package_async as *const (),  // 0xa0
    license_result as *const (),             // 0xa8
    is_license_valid as *const (),           // 0xb0
    close as *const (),                      // 0xb8 a licence
    missing::<24> as *const (),              // 0xc0 can acquire for store id
    missing::<25> as *const (),              // 0xc8
    missing::<26> as *const (),              // 0xd0 can acquire for package
    missing::<27> as *const (),              // 0xd8
    game_license_async as *const (),         // 0xe0
    game_license_result as *const (),        // 0xe8
    missing::<30> as *const (),              // 0xf0 add-on licences
    missing::<31> as *const (),              // 0xf8
    missing::<32> as *const (),              // 0x100
    consumable_balance_async as *const (),   // 0x108
    count_status as *const (),               // 0x110
    report_fulfillment_async as *const (),   // 0x118
    count_status as *const (),               // 0x120
    user_id_async as *const (),              // 0x128 collections id
    size_status as *const (),                // 0x130
    string_status as *const (),              // 0x138
    user_id_async as *const (),              // 0x140 purchase id
    size_status as *const (),                // 0x148
    string_status as *const (),              // 0x150
    missing::<43> as *const (),              // 0x158 licence token
    missing::<44> as *const (),              // 0x160
    missing::<45> as *const (),              // 0x168
    missing::<46> as *const (),              // 0x170
    missing::<47> as *const (),              // 0x178
    missing::<48> as *const (),              // 0x180
    purchase_ui_async as *const (),          // 0x188
    status as *const (),                     // 0x190
    missing::<51> as *const (),              // 0x198 rate and review
    missing::<52> as *const (),              // 0x1a0
    redeem_ui_async as *const (),            // 0x1a8
    status as *const (),                     // 0x1b0
    updates_async as *const (),              // 0x1b8
    count_status as *const (),               // 0x1c0
    array_status as *const (),               // 0x1c8
    missing::<58> as *const (),              // 0x1d0 download updates
    missing::<59> as *const (),              // 0x1d8
    install_async as *const (),              // 0x1e0 updates
    status as *const (),                     // 0x1e8
    install_async as *const (),              // 0x1f0 packages by store id
    count_status as *const (),               // 0x1f8
    array_status as *const (),               // 0x200
    package_identifier as *const (),         // 0x208
    register as *const (),                   // 0x210 game licence changed
    unregister as *const (),                 // 0x218
    register as *const (),                   // 0x220 package licence lost
    unregister as *const (),                 // 0x228
    missing::<70> as *const (),              // 0x230
    license_for_durables_async as *const (), // 0x238
    license_result as *const (),             // 0x240
    missing::<73> as *const (),              // 0x248 associated products page
    missing::<74> as *const (),              // 0x250
    product_page_ui_async as *const (),      // 0x258
    status as *const (),                     // 0x260
    missing::<77> as *const (),
    missing::<78> as *const (),
    missing::<79> as *const (),
    missing::<80> as *const (),
    missing::<81> as *const (),
    missing::<82> as *const (),
    missing::<83> as *const (),
    missing::<84> as *const (),
    missing::<85> as *const (),
    missing::<86> as *const (),
    missing::<87> as *const (),
    missing::<88> as *const (),
    missing::<89> as *const (),
    missing::<90> as *const (),
    missing::<91> as *const (),
]);

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::*;
    use crate::modules::xgameruntime::method;

    fn block() -> AsyncBlock {
        AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        }
    }

    #[test]
    fn offline_async_calls_report_network_error_from_their_result_slots() {
        assert!(VTABLE.0.len() > 0x260 / 8);

        let this: This = &OBJECT;
        type StoreIdAsync =
            extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
        type ReportFulfillmentAsync = extern "system" fn(
            This,
            Handle,
            *const c_char,
            u32,
            *const c_void,
            *mut AsyncBlock,
        ) -> HRESULT;
        type PurchaseUiAsync = extern "system" fn(
            This,
            Handle,
            *const c_char,
            *const c_char,
            *const c_char,
            *mut AsyncBlock,
        ) -> HRESULT;
        type RedeemUiAsync = extern "system" fn(
            This,
            Handle,
            *const c_char,
            *const *const c_char,
            usize,
            bool,
            *mut AsyncBlock,
        ) -> HRESULT;
        type StatusResult = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
        type CountResult = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;

        let mut b = block();
        assert_eq!(
            method::<StoreIdAsync>(&OBJECT, 0x258)(
                this,
                handle(&CONTEXT),
                c"9DUMMY".as_ptr(),
                &mut b,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        assert_eq!(
            method::<StatusResult>(&OBJECT, 0x260)(this, &mut b),
            NETWORK_ERROR
        );

        let mut b = block();
        let mut remaining = 7u32;
        assert_eq!(
            method::<ReportFulfillmentAsync>(&OBJECT, 0x118)(
                this,
                handle(&CONTEXT),
                c"9DUMMY".as_ptr(),
                1,
                std::ptr::null(),
                &mut b,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        assert_eq!(
            method::<CountResult>(&OBJECT, 0x120)(this, &mut b, &mut remaining),
            NETWORK_ERROR
        );
        assert_eq!(remaining, 7);

        let mut b = block();
        assert_eq!(
            method::<PurchaseUiAsync>(&OBJECT, 0x188)(
                this,
                handle(&CONTEXT),
                c"9DUMMY".as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                &mut b,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        assert_eq!(
            method::<StatusResult>(&OBJECT, 0x190)(this, &mut b),
            NETWORK_ERROR
        );

        let mut b = block();
        assert_eq!(
            method::<RedeemUiAsync>(&OBJECT, 0x1a8)(
                this,
                handle(&CONTEXT),
                c"DUMMY-TOKEN".as_ptr(),
                std::ptr::null(),
                0,
                false,
                &mut b,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        assert_eq!(
            method::<StatusResult>(&OBJECT, 0x1b0)(this, &mut b),
            NETWORK_ERROR
        );

        let mut b = block();
        let mut balance = 3u32;
        assert_eq!(
            method::<StoreIdAsync>(&OBJECT, 0x108)(
                this,
                handle(&CONTEXT),
                c"9DUMMY".as_ptr(),
                &mut b,
            ),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        assert_eq!(
            method::<CountResult>(&OBJECT, 0x110)(this, &mut b, &mut balance),
            NETWORK_ERROR
        );
        assert_eq!(balance, 3);
    }

    #[test]
    fn the_game_is_licensed_and_the_store_is_offline() {
        let this: This = &OBJECT;
        assert_eq!(size_of::<GameLicense>(), 104);
        type Begin = extern "system" fn(This, Handle, *mut AsyncBlock) -> HRESULT;
        type Result = extern "system" fn(This, *mut AsyncBlock, *mut GameLicense) -> HRESULT;
        let mut b = block();
        assert_eq!(
            method::<Begin>(&OBJECT, 0xe0)(this, handle(&CONTEXT), &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        let mut license = std::mem::MaybeUninit::<GameLicense>::zeroed();
        assert_eq!(
            method::<Result>(&OBJECT, 0xe8)(this, &mut b, license.as_mut_ptr()),
            S_OK
        );
        // SAFETY: written by the call.
        let license = unsafe { license.assume_init() };
        assert!(license.is_active && !license.is_trial);

        let mut b = block();
        assert_eq!(
            method::<Begin>(&OBJECT, 0x1b8)(this, handle(&CONTEXT), &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), NETWORK_ERROR);
        type Count = extern "system" fn(This, *mut AsyncBlock, *mut u32) -> HRESULT;
        assert_eq!(
            method::<Count>(&OBJECT, 0x1c0)(this, &mut b, &mut 0),
            NETWORK_ERROR
        );

        type Durable = extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
        type License = extern "system" fn(This, *mut AsyncBlock, *mut Handle) -> HRESULT;
        let mut b = block();
        let durable = method::<Durable>(&OBJECT, 0x238);
        assert_eq!(
            durable(this, handle(&CONTEXT), c"9XYZ".as_ptr(), &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        let mut l = std::ptr::null();
        assert_eq!(
            method::<License>(&OBJECT, 0x240)(this, &mut b, &mut l),
            S_OK
        );
        assert!(!method::<extern "system" fn(This, Handle) -> bool>(
            &OBJECT, 0xb0
        )(this, l));
    }

    #[test]
    fn a_store_id_without_a_package_is_an_invalid_argument() {
        type Query = extern "system" fn(This, *const c_char, usize, *mut u8) -> HRESULT;
        let query = method::<Query>(&OBJECT, 0x208);
        let mut id = [0u8; 33];
        assert_eq!(
            query(&OBJECT, c"9NOTINSTALLED".as_ptr(), 33, id.as_mut_ptr()),
            E_INVALIDARG
        );
    }

    /// Pins the durable allowlist for the duration of a test, so tests do
    /// not read the process environment.
    struct TestDurablesGuard;

    impl TestDurablesGuard {
        fn set(ids: Vec<String>) -> Self {
            TEST_OWNED_DURABLES.with(|cell| *cell.borrow_mut() = Some(ids));
            Self
        }
    }

    impl Drop for TestDurablesGuard {
        fn drop(&mut self) {
            TEST_OWNED_DURABLES.with(|cell| *cell.borrow_mut() = None);
        }
    }

    /// The durable licence query through the vtable, as the title calls it.
    fn durable_is_valid(ctx: Handle, id: *const c_char) -> bool {
        let this: This = &OBJECT;
        type Durable = extern "system" fn(This, Handle, *const c_char, *mut AsyncBlock) -> HRESULT;
        type License = extern "system" fn(This, *mut AsyncBlock, *mut Handle) -> HRESULT;
        type Valid = extern "system" fn(This, Handle) -> bool;
        let mut b = block();
        assert_eq!(
            method::<Durable>(&OBJECT, 0x238)(this, ctx, id, &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        let mut license = std::ptr::null();
        assert_eq!(
            method::<License>(&OBJECT, 0x240)(this, &mut b, &mut license),
            S_OK
        );
        method::<Valid>(&OBJECT, 0xb0)(this, license)
    }

    #[test]
    fn parse_owned_durables_handles_disabled_and_lists() {
        assert!(parse_owned_durables("").is_empty());
        assert!(parse_owned_durables("   ").is_empty());
        assert!(parse_owned_durables("none").is_empty());
        assert!(parse_owned_durables("NONE").is_empty());
        assert!(parse_owned_durables("Off").is_empty());
        assert!(parse_owned_durables("false").is_empty());
        assert!(parse_owned_durables("0").is_empty());

        assert_eq!(
            parse_owned_durables("9PN4LLBR8RCH, 9PLVSSH8849X"),
            vec!["9PN4LLBR8RCH", "9PLVSSH8849X"]
        );
        assert_eq!(
            parse_owned_durables("  9pn4llbr8rch   9PLVSSH8849X, 9PN4LLBR8RCH , "),
            vec!["9PN4LLBR8RCH", "9PLVSSH8849X"]
        );
        // Tokens that cannot be a store id are skipped.
        assert_eq!(
            parse_owned_durables("9PN4LLBR8RCH, bad;id, 9PLVSSH8849X"),
            vec!["9PN4LLBR8RCH", "9PLVSSH8849X"]
        );
    }

    #[test]
    fn configured_durables_follow_the_switches_and_the_list() {
        assert!(configured_durables(None, None, None).is_empty());
        assert!(configured_durables(Some("0"), Some(""), Some("none")).is_empty());
        assert_eq!(
            configured_durables(Some("1"), None, None),
            vec![ULTIMATE_EDITION_ID]
        );
        assert_eq!(
            configured_durables(None, Some(" 1 "), None),
            vec![VICE_CITY_PACK_ID]
        );
        assert_eq!(
            configured_durables(Some("1"), Some("1"), Some("9OTHER00000, 9pn4llbr8rch")),
            vec![ULTIMATE_EDITION_ID, VICE_CITY_PACK_ID, "9OTHER00000"]
        );
    }

    #[test]
    fn durables_are_unowned_without_configuration() {
        let _guard = TestDurablesGuard::set(Vec::new());
        let ctx = handle(&CONTEXT);
        assert!(!durable_is_valid(ctx, c"9PN4LLBR8RCH".as_ptr()));
        assert!(!durable_is_valid(ctx, c"9PLVSSH8849X".as_ptr()));
        assert!(!durable_is_valid(ctx, c"9XYZ".as_ptr()));
    }

    #[test]
    fn configured_durables_answer_the_licence_query() {
        let _guard = TestDurablesGuard::set(configured_durables(
            Some("1"),
            Some("1"),
            Some("9OTHER00000"),
        ));
        let ctx = handle(&CONTEXT);
        assert!(durable_is_valid(ctx, c"9PN4LLBR8RCH".as_ptr()));
        assert!(durable_is_valid(ctx, c"9pn4llbr8rch".as_ptr()));
        assert!(durable_is_valid(ctx, c"9PLVSSH8849X".as_ptr()));
        assert!(durable_is_valid(ctx, c"9OTHER00000".as_ptr()));
        assert!(!durable_is_valid(ctx, c"9XYZ".as_ptr()));
        // Null, empty and padded ids grant nothing.
        assert!(!durable_is_valid(ctx, std::ptr::null()));
        assert!(!durable_is_valid(ctx, c"".as_ptr()));
        let padded = CStr::from_bytes_with_nul(b" 9PN4LLBR8RCH \0").unwrap();
        assert!(!durable_is_valid(ctx, padded.as_ptr()));
    }
}
