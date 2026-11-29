//! Example v1 C ABI plugin that subscribes to a host event.
//!
//! Unlike `hello-plugin` (which uses `export_plugin!` for lifecycle only), this
//! example calls the host table directly to demonstrate packet/event interop.

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use axion_api::abi::{
    AxionEventContext, AxionHostApiV1, AxionPlayerEvent, AxionPluginV1, AXION_HANDLE_NONE,
    AXION_INVALID_ARG, AXION_OK,
};
use axion_api::util::{axion_str_const, str_from_axion};

static HOST: AtomicPtr<AxionHostApiV1> = AtomicPtr::new(ptr::null_mut());
static PLUGIN: AtomicU64 = AtomicU64::new(0);
static SUBSCRIPTION: AtomicU64 = AtomicU64::new(AXION_HANDLE_NONE);

#[used]
#[unsafe(no_mangle)]
pub static AXION_PLUGIN_V1: AxionPluginV1 = AxionPluginV1 {
    struct_size: core::mem::size_of::<AxionPluginV1>() as u32,
    version: 1,
    min_host_abi: axion_api::abi::AXION_ABI_VERSION,
    flags: 0,
    name: axion_str_const("event-plugin"),
    api_version: axion_str_const("0.1.0"),
    on_load: Some(axion_plugin_on_load),
    on_enable: Some(axion_plugin_on_enable),
    on_disable: Some(axion_plugin_on_disable),
    on_unload: Some(axion_plugin_on_unload),
};

/// Returns the exported v1 descriptor.
#[unsafe(no_mangle)]
pub extern "C" fn axion_plugin_descriptor_v1() -> *const AxionPluginV1 {
    &AXION_PLUGIN_V1
}

/// Subscribes to `EVENT_PLAYER_JOIN` using the host table.
///
/// # Safety
/// `host` must be a live v1 table; the contract is enforced by the loader.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn axion_plugin_on_load(
    host: *const AxionHostApiV1,
    plugin: u64,
) -> u32 {
    if host.is_null() {
        return AXION_INVALID_ARG;
    }
    // SAFETY: the loader guarantees a live, compatible host table.
    let host_ref = unsafe { &*host };
    if host_ref.struct_size as usize != size_of::<AxionHostApiV1>()
        || host_ref.version != 1
        || host_ref.abi_version != axion_api::abi::AXION_ABI_VERSION
    {
        return AXION_INVALID_ARG;
    }
    HOST.store(host as *mut AxionHostApiV1, Ordering::SeqCst);
    PLUGIN.store(plugin, Ordering::SeqCst);

    let mut subscription = AXION_HANDLE_NONE;
    // SAFETY: `host_ref` is live and `subscription` is writable for this call.
    let status = unsafe {
        host_ref.subscribe(
            plugin,
            axion_api::EVENT_PLAYER_JOIN,
            0,
            on_player_join,
            ptr::null_mut(),
            &mut subscription,
        )
    };
    if status == AXION_OK {
        SUBSCRIPTION.store(subscription, Ordering::SeqCst);
    }
    status
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn axion_plugin_on_enable(_plugin: u64) -> u32 {
    AXION_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn axion_plugin_on_disable(plugin: u64) {
    unsubscribe(plugin);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn axion_plugin_on_unload() {
    unsubscribe(PLUGIN.load(Ordering::SeqCst));
}

/// Removes the join subscription and clears stored host state.
///
/// # Safety
/// The stored host pointer, if any, came from the loader and remains live while
/// the library is loaded.
unsafe fn unsubscribe(plugin: u64) {
    let subscription = SUBSCRIPTION.swap(AXION_HANDLE_NONE, Ordering::SeqCst);
    let host = HOST.swap(ptr::null_mut(), Ordering::SeqCst);
    if subscription == AXION_HANDLE_NONE || host.is_null() {
        return;
    }
    // SAFETY: both pointers were supplied by the loader and remain live here.
    let host = unsafe { &*host };
    let _ = unsafe { host.unsubscribe(plugin, subscription) };
}

/// Logs every player join event delivered by the host.
///
/// # Safety
/// Both pointers come from the host and are valid for the callback duration.
unsafe extern "C" fn on_player_join(ctx: *const AxionEventContext, payload: *const c_void) {
    if ctx.is_null() || payload.is_null() {
        return;
    }
    // SAFETY: the host supplies a readable context for the call.
    let ctx = unsafe { &*ctx };
    if ctx.size != size_of::<AxionEventContext>() as u32
        || ctx.version != 1
        || ctx.event_type != axion_api::EVENT_PLAYER_JOIN
        || ctx.host.is_null()
    {
        return;
    }
    // SAFETY: the host supplies a live host table and matching event payload.
    let host = unsafe { &*ctx.host };
    let event = unsafe { &*(payload as *const AxionPlayerEvent) };
    let name = unsafe { str_from_axion(event.name) };
    let message = format!("event-plugin saw join: {name}");
    // SAFETY: `message` is alive and UTF-8 for the duration of the call.
    let _ = unsafe { host.log(2, &message) };
}
