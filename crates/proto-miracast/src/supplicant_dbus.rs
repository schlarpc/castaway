//! wpa_supplicant's fourth control surface: D-Bus, for the one thing the control socket
//! cannot say.
//!
//! [MS-MICE] §3.1.3 requires a sink to carry a WSC Vendor Extension attribute (`0x1049`,
//! [`crate::mice::vendor_extension`]) in its Beacons and Probe Responses; a source that
//! does not see capability bit 0 *"MUST fall back to using standard Miracast"* — back
//! into the Wi-Fi Direct group formation that MICE exists to avoid. So the attribute is
//! not decoration: it is the whole of how a Windows source learns the infrastructure path
//! is on offer.
//!
//! ## Why this is not a control-socket command
//!
//! The WFD IE is a whole information element, and `WFD_SUBELEM_SET` takes our bytes
//! verbatim ([`crate::backend_linux`]). This one is an attribute *inside* the WSC element
//! wpa_supplicant assembles itself, field by field, and no control-socket command reaches
//! into it. The near-miss worth naming, because it is the only similarly spelled knob and
//! it does not work: `wps_vendor_ext_m1` in the config file rides in WPS message **M1**,
//! during enrolment, and never appears in a beacon.
//!
//! What does reach it, read out of wpa_supplicant 2.11:
//!
//! - `fi.w1.wpa_supplicant1.Group` has a writable `WPSVendorExtensions` property (`aay`,
//!   at most ten). Its setter (`dbus_new_handlers_p2p.c`) writes
//!   `hapd->conf->wps_vendor_ext[]` and then calls `hostapd_update_wps()`, so a group
//!   that is already up re-emits its elements immediately.
//! - Those buffers reach the air through `wps_build_vendor_ext()`, which `wps_set_ie()`
//!   calls once for the Beacon IE and again for the Probe Response IE
//!   (`src/wps/wps_registrar.c`) — both of the frames [MS-MICE] §1.3 names.
//!
//! ## What this needs from the deployment
//!
//! The daemon must be started with `-u`, and the bus policy must let us talk to it. The
//! NixOS module in `flake.nix` does both; a hand-run `wpa_supplicant` without `-u` fails
//! here with [`MiracastError::SupplicantDbus`] and leaves the sink working as an ordinary
//! Wi-Fi Direct sink, which is the honest degradation.

use std::time::Duration;

use tokio::time::Instant;
use zbus::zvariant::OwnedObjectPath;

use crate::error::MiracastError;

/// The daemon's well-known bus name.
const SERVICE: &str = "fi.w1.wpa_supplicant1";
/// Its root object, where `GetInterface` lives.
const ROOT_PATH: &str = "/fi/w1/wpa_supplicant1";
/// The interface the root object answers on.
const ROOT_IFACE: &str = "fi.w1.wpa_supplicant1";
/// The per-interface P2P interface, which points at the group object.
const P2PDEVICE_IFACE: &str = "fi.w1.wpa_supplicant1.Interface.P2PDevice";
/// The group object's own interface, which owns the property we are here for.
const GROUP_IFACE: &str = "fi.w1.wpa_supplicant1.Group";
/// The property itself.
const VENDOR_EXT_PROPERTY: &str = "WPSVendorExtensions";

/// How long to wait for the group object to appear after the group interface does.
///
/// Both come from the same event inside the daemon (`wpas_notify_p2p_group_started`
/// registers the object; the control socket's `P2P-GROUP-STARTED` is emitted beside it),
/// but they reach us over two different sockets, so the order is not ours to assume. A
/// deadline-bounded poll rather than a sleep, per ground rule 6: an expiry here says
/// *which* object never appeared.
const GROUP_OBJECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often to re-ask for the group object while waiting.
const GROUP_OBJECT_POLL: Duration = Duration::from_millis(100);

/// The object path the daemon returns for "this interface is in no group".
const NO_GROUP: &str = "/";

/// Put one WSC Vendor Extension attribute into a live group's Beacon and Probe Response.
///
/// `group_iface` is the *group* interface (`p2p-wlan0-0`), not the parent radio: the
/// group object hangs off the interface that owns the group, and the parent's
/// `P2PDevice.Group` is `/`.
///
/// Replaces the whole vendor-extension list, which is what we want — this sink has
/// exactly one to install, and a second call after a group restart must not accumulate.
///
/// # Errors
/// [`MiracastError::SupplicantDbus`] if the bus is unreachable, the daemon is not on it
/// (started without `-u`), the interface or group object does not exist, or the daemon
/// refuses the property.
pub async fn install_wps_vendor_extension(
    group_iface: &str,
    extension: &[u8],
) -> Result<(), MiracastError> {
    let connection = zbus::Connection::system()
        .await
        .map_err(|e| dbus_error("connecting to the system bus", &e))?;

    let root = zbus::Proxy::new(&connection, SERVICE, ROOT_PATH, ROOT_IFACE)
        .await
        .map_err(|e| dbus_error("opening the wpa_supplicant root object", &e))?;
    let interface: OwnedObjectPath = root
        .call("GetInterface", &(group_iface,))
        .await
        .map_err(|e| dbus_error(&format!("looking up interface `{group_iface}`"), &e))?;

    let group = group_object(&connection, &interface).await?;

    let group_proxy = zbus::Proxy::new(&connection, SERVICE, group, GROUP_IFACE)
        .await
        .map_err(|e| dbus_error("opening the group object", &e))?;
    group_proxy
        .set_property(VENDOR_EXT_PROPERTY, vec![extension.to_vec()])
        .await
        .map_err(|e| dbus_error("setting WPSVendorExtensions", &e))?;
    Ok(())
}

/// Poll an interface's `P2PDevice.Group` until it names a group, or the deadline passes.
async fn group_object(
    connection: &zbus::Connection,
    interface: &OwnedObjectPath,
) -> Result<OwnedObjectPath, MiracastError> {
    // Uncached, and that is the whole reason this is a builder rather than
    // `Proxy::new`. zbus caches properties by default and refreshes them from
    // `PropertiesChanged`; this loop exists precisely because the value is expected to
    // change underneath us, and a cached read would poll the same `/` until the deadline
    // and then report a group that had been there for seconds.
    let p2p = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(connection)
        .destination(SERVICE)
        .and_then(|b| b.path(interface.clone()))
        .and_then(|b| b.interface(P2PDEVICE_IFACE))
        .map_err(|e| dbus_error("addressing the interface's P2PDevice object", &e))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| dbus_error("opening the interface's P2PDevice object", &e))?;

    let deadline = Instant::now() + GROUP_OBJECT_TIMEOUT;
    loop {
        let group: OwnedObjectPath = p2p
            .get_property("Group")
            .await
            .map_err(|e| dbus_error("reading P2PDevice.Group", &e))?;
        if group.as_str() != NO_GROUP {
            return Ok(group);
        }
        if Instant::now() >= deadline {
            return Err(MiracastError::SupplicantDbus(format!(
                "{} still reports no group object after {}s",
                interface.as_str(),
                GROUP_OBJECT_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(GROUP_OBJECT_POLL).await;
    }
}

/// One rendering for every bus failure: what we were doing, and what it said.
///
/// Generic over the cause because the two halves of `zbus` report differently — method
/// calls fail with [`zbus::Error`], property access with [`zbus::fdo::Error`] — and the
/// distinction means nothing here.
///
/// The cause is rendered rather than wrapped because nothing above recovers differently
/// per cause — every one of them ends the same way, with a sink that is a perfectly good
/// Wi-Fi Direct sink and invisible to MICE.
fn dbus_error(doing: &str, cause: &impl std::fmt::Display) -> MiracastError {
    MiracastError::SupplicantDbus(format!("{doing}: {cause}"))
}
