//! Ask Windows' *own* Miracast IE provider to put the WFD information element on the
//! air, instead of trying to spell it ourselves.
//!
//! This is the second half of `docs/miracast-protocol-notes.md` §7.7(c), and it exists
//! because the first half — `wfd-probe.rs` — measured the wrong door. That spike attached
//! our IE to a `WiFiDirectAdvertisement` and was refused the moment the OUI was
//! `50:6f:9a`, and concluded Windows reserves the WFA OUI. It does. What it does not do
//! is reserve it *system-wide*.
//!
//! # What the disassembly says (steamdick, Windows 11 26200, public PDBs)
//!
//! `WiFiDirectAdvertisement::StartAdvertisement` calls
//! `wlanapi!WlanLowPrivNotifyVsIeProviderInt` with a **hard-coded** provider GUID,
//! `{4D50EE01-EEE0-4E5D-9A41-2F5F32044192}`. That provider —
//! `wlansvc!WfdDeviceApiIeProvider` — validates what it is handed:
//! `ValidateAdvertisementIes` walks the IE list and throws `ERROR_INVALID_DATA` (13)
//! with the string *"Rejecting IE due to WFA or MSFT OUI."* against a literal table of
//! `50 6f 9a` and `00 50 f2`. Its only inputs are a length and a byte pointer — no token,
//! no package identity, no capability — which is why MSIX would not have helped.
//!
//! But `RpcWlanNotifyVsIeProvider{,Ex,LowPriv}` take the **provider GUID from the
//! caller**, and `VsIeProviderManagerNotifyProvider` dispatches on it with no check of
//! who is calling. `ValidateAdvertisementIes` lives only inside that one provider. The
//! Miracast provider is a different one — `{B7D94B4D-5DB1-4E70-B5C3-DD003EEEBE66}` →
//! `WiFiDisplay.dll` — and it does not take IE bytes at all. It takes a *command*, and
//! two of its commands are "be a Miracast sink" and "here is your control port". It then
//! builds the WFD IE itself, under the OUI it is allowed to use.
//!
//! So this spike asks the blessed provider to do the thing, rather than asking the
//! validating provider for permission to do it ourselves.
//!
//! # The call, from `CMiracastSinkSessionMgr::EnableProvider`
//!
//! ```text
//! DWORD WlanNotifyVsIeProviderExInt(HANDLE hWfd, const GUID*, DWORD cb, BYTE* msg);
//! ```
//!
//! Synchronous, plain Win32 return, `0` = success (`13` = the content rejection above,
//! `1168` = unknown provider GUID, `87` = bad args). The message is 20 bytes for every
//! command, and the fields below were traced from `MiracastIeProviderNotify` down to
//! `CDeviceInformationSubelementEncoder::EncodeSubelement` — i.e. to the same WFD
//! subelement type 0, length 6 that [`DeviceInformation::sink`] builds on Linux:
//!
//! | offset | width | command 0 (Enable) | command 3 (SetSinkMode) |
//! |---|---|---|---|
//! | 0x00 | u32 | `0` | `3` |
//! | 0x04 | u32 | `LCPSupported` → device-info bit 8 | device type: **1 = Primary Sink**, 0 tears down |
//! | 0x08 | u32 | `TimeSyncSupported` → bit 9 | — |
//! | 0x0c | u32 | → bit 14; in-box producers send 0 | — |
//! | 0x10 | u16 | `SessionMgmtControlPort` (7236) | — |
//!
//! The `Ex` form is deliberate: the handle is the refcount key the service reaps the
//! advertisement against, and the handle-less variant passes NULL, which nothing runs
//! down — the IE would outlive the process.
//!
//! # What it found, 2026-09-18
//!
//! Every call returned `ERROR_SUCCESS`, from the ordinary unelevated `dma.space` account
//! with no package identity, on `steamdick` (10.0.26200.9457). A second radio driving
//! `fi.w1.wpa_supplicant1.Interface.P2PDevice.Find` then read the peer's `IEs` property
//! — which wpa_supplicant populates only from a peer's WFD IE — and got
//! `00 0006 0011 1c44 0006`: WFD Device Information, **Primary Sink**, session
//! **available**, control port **7236**. Running with `--port=7777` turns that into
//! `00 0006 0011 1e61 0006`, so the field at `+0x10` is the control port and the value
//! is ours rather than a Windows default. Teardown leaves nothing behind: after
//! `set_sink_mode(0)` and `disable`, a flushed `Find` does not list the box at all.
//!
//! What a run does **not** prove is that a session can follow. This puts an
//! advertisement on the air; it does not say who answers when a source acts on it, and
//! `SetSinkMode` may have told the in-box `WiFiDisplay.dll` sink that *it* is on duty.
//! See §7.7(d) of the protocol notes.
//!
//! Exports are resolved at run time rather than linked, so a missing one is a line of
//! output instead of a process that will not start — which is the difference between
//! learning something and learning nothing.
//!
//! ```text
//! wfd-sink-provider [--hold=SECS] [--port=7236] [--role=1] [--no-publisher] [--keep]
//! ```

fn main() -> Result<(), Box<dyn std::error::Error>> {
    imp::run()
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "a spike against undocumented wlanapi exports: the whole question is what \
              the raw FFI returns. Every block below states its invariant."
)]
mod imp {
    use std::ffi::c_void;
    use std::time::Duration;

    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
        WiFiDirectAdvertisementPublisherStatus,
        WiFiDirectAdvertisementPublisherStatusChangedEventArgs, WiFiDirectError,
    };
    use windows::Foundation::TypedEventHandler;

    /// `{B7D94B4D-5DB1-4E70-B5C3-DD003EEEBE66}` — the Miracast IE provider, registered
    /// under `HKLM\SYSTEM\CCS\Services\WlanSvc\Parameters\VendorSpecificIEProviders` and
    /// backed by `WiFiDisplay.dll`.
    const MIRACAST_IE_PROVIDER: Guid = Guid {
        data1: 0xB7D9_4B4D,
        data2: 0x5DB1,
        data3: 0x4E70,
        data4: [0xB5, 0xC3, 0xDD, 0x00, 0x3E, 0xEE, 0xBE, 0x66],
    };

    /// Command selectors accepted by `WiFiDisplay.dll!MiracastIeProviderNotify`.
    const CMD_ENABLE: u32 = 0;
    const CMD_DISABLE: u32 = 1;
    const CMD_SET_SINK_MODE: u32 = 3;

    /// The WFD device type command 3 carries. The in-box sink sends 1; the decoder only
    /// accepts peers of type 1 (Primary Sink) or 3.
    const PRIMARY_SINK: u32 = 1;

    /// Every provider message is this long, whatever the command.
    const MSG_LEN: u32 = 0x14;

    /// Spelled out rather than taken from `windows::core` so the 16 bytes this spike
    /// actually sends are visible in the source.
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// The 20-byte command buffer, built field by field at the offsets above.
    #[derive(Default)]
    struct Message([u8; MSG_LEN as usize]);

    impl Message {
        fn command(command: u32) -> Self {
            let mut msg = Self::default();
            msg.put_u32(0x00, command);
            msg
        }

        /// Command 0. `lcp` and `time_sync` become device-information bits 8 and 9; the
        /// in-box producers send neither, and neither do we — this sink answers
        /// `wfd_content_protection: none` and has no time-sync to offer.
        fn enable(port: u16) -> Self {
            let mut msg = Self::command(CMD_ENABLE);
            msg.put_u32(0x04, 0);
            msg.put_u32(0x08, 0);
            msg.put_u32(0x0c, 0);
            // Native-endian in the struct; the encoder byte-swaps it into the subelement,
            // where the port is big-endian on the wire. If a scan shows 0x441c rather
            // than 0x1c44, this is the field that was wrong.
            msg.put_u16(0x10, port);
            msg
        }

        /// Command 3. `role` is the WFD device type — 1 to become a sink, 0 to stop.
        fn set_sink_mode(role: u32) -> Self {
            let mut msg = Self::command(CMD_SET_SINK_MODE);
            msg.put_u32(0x04, role);
            msg
        }

        fn put_u32(&mut self, at: usize, value: u32) {
            self.0[at..at + 4].copy_from_slice(&value.to_ne_bytes());
        }

        fn put_u16(&mut self, at: usize, value: u16) {
            self.0[at..at + 2].copy_from_slice(&value.to_ne_bytes());
        }

        fn hex(&self) -> String {
            self.0.iter().map(|b| format!("{b:02x}")).collect()
        }
    }

    type WfdOpenHandle = unsafe extern "system" fn(u32, *mut u32, *mut *mut c_void) -> u32;
    type WfdCloseHandle = unsafe extern "system" fn(*mut c_void) -> u32;
    type NotifyVsIeProviderEx =
        unsafe extern "system" fn(*mut c_void, *const Guid, u32, *const u8) -> u32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn GetLastError() -> u32;
    }

    /// Resolve one export, or say which one was missing.
    ///
    /// Run-time resolution is the point: `WlanWfdStartGO` and `WFDSetAdditionalIEsInt`
    /// are still *exported* on this build and are `mov eax,0x78; ret` stubs, so presence
    /// proves nothing and absence must not be fatal to the run.
    fn resolve(module: *mut c_void, name: &str) -> Option<*mut c_void> {
        let mut symbol = name.as_bytes().to_vec();
        symbol.push(0);
        // SAFETY: `module` came from LoadLibraryA and is non-null (checked by the
        // caller); `symbol` is a NUL-terminated buffer that outlives the call.
        let address = unsafe { GetProcAddress(module, symbol.as_ptr()) };
        if address.is_null() {
            println!("MISSING {name}");
            None
        } else {
            println!("FOUND   {name}");
            Some(address)
        }
    }

    /// One provider call, printed the way an RE session wants to read it.
    fn notify(
        call: NotifyVsIeProviderEx,
        handle: *mut c_void,
        what: &str,
        message: &Message,
    ) -> u32 {
        // SAFETY: `call` is the address of `WlanNotifyVsIeProviderExInt`, whose
        // signature is declared above from its disassembly; the GUID is a 16-byte
        // `repr(C)` value and the buffer is exactly the `MSG_LEN` bytes the length
        // argument claims. Both outlive the synchronous call.
        let status = unsafe { call(handle, &MIRACAST_IE_PROVIDER, MSG_LEN, message.0.as_ptr()) };
        println!(
            "CALL    {what} msg={} -> {status} ({})",
            message.hex(),
            win32_name(status)
        );
        status
    }

    /// The four return codes this path is known to produce, so a number is a diagnosis.
    fn win32_name(status: u32) -> &'static str {
        match status {
            0 => "ERROR_SUCCESS",
            5 => "ERROR_ACCESS_DENIED — the gate is WFDOpenHandle or the RPC, not content",
            13 => "ERROR_INVALID_DATA — the WFA/MSFT OUI rejection",
            87 => "ERROR_INVALID_PARAMETER — the message shape is wrong",
            1168 => "ERROR_NOT_FOUND — the provider GUID is not registered",
            _ => "?",
        }
    }

    struct Options {
        hold: u64,
        port: u16,
        role: u32,
        publisher: bool,
        keep: bool,
    }

    impl Options {
        fn from_args() -> Self {
            let args: Vec<String> = std::env::args().skip(1).collect();
            let has = |f: &str| args.iter().any(|a| a == f);
            let value = |f: &str| {
                args.iter()
                    .find_map(|a| a.strip_prefix(f))
                    .map(str::to_owned)
            };
            Self {
                hold: value("--hold=").and_then(|v| v.parse().ok()).unwrap_or(120),
                port: value("--port=")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(7236),
                role: value("--role=")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(PRIMARY_SINK),
                // The provider decides what the WFD IE says; something still has to be
                // beaconing for it to say it on. An advertisement with no IE at all is
                // the one shape `wfd-probe` proved reaches `Started` unprivileged.
                publisher: !has("--no-publisher"),
                // Leave sink mode on at exit. Off by default: this flips a machine-wide
                // service state, and a spike that leaves the box advertising as a
                // Miracast sink after it exits is a bad neighbour.
                keep: has("--keep"),
            }
        }
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let opts = Options::from_args();
        println!(
            "CONFIG port={} role={} publisher={} hold={}s keep={}",
            opts.port, opts.role, opts.publisher, opts.hold, opts.keep
        );

        // SAFETY: a NUL-terminated literal, and the handle is checked below.
        let wlanapi = unsafe { LoadLibraryA(c"wlanapi.dll".to_bytes_with_nul().as_ptr()) };
        if wlanapi.is_null() {
            // SAFETY: no intervening call could have reset the thread's last error.
            return Err(format!("LoadLibraryA(wlanapi.dll) failed: {}", unsafe {
                GetLastError()
            })
            .into());
        }

        // The whole export surface this spike depends on, reported before anything is
        // called, because "which of these exist on this build" is itself a finding.
        for name in [
            "WlanNotifyVsIeProviderInt",
            "WlanNotifyVsIeProviderExInt",
            "WlanLowPrivNotifyVsIeProviderInt",
            "WFDOpenHandle",
            "WFDOpenHandleInt",
            "WFDCloseHandle",
            "WFDStartDisplaySink",
        ] {
            let _ = resolve(wlanapi, name);
        }

        let notify_ex = resolve(wlanapi, "WlanNotifyVsIeProviderExInt")
            .ok_or("wlanapi.dll exports no WlanNotifyVsIeProviderExInt on this build")?;
        // SAFETY: transmuting an export address to the signature its disassembly shows.
        // Wrong here means a crash rather than a wrong answer, which is the honest
        // failure mode for a spike.
        let notify_ex: NotifyVsIeProviderEx = unsafe { std::mem::transmute(notify_ex) };

        let open = resolve(wlanapi, "WFDOpenHandleInt")
            .or_else(|| resolve(wlanapi, "WFDOpenHandle"))
            .ok_or("wlanapi.dll exports neither WFDOpenHandleInt nor WFDOpenHandle")?;
        // SAFETY: as above — `WFDOpenHandle`'s signature is documented, and the `Int`
        // variant takes the same three arguments.
        let open: WfdOpenHandle = unsafe { std::mem::transmute(open) };

        let mut negotiated = 0u32;
        let mut handle: *mut c_void = std::ptr::null_mut();
        // SAFETY: both out-parameters are live locals for the duration of the call.
        let status = unsafe { open(1, &mut negotiated, &mut handle) };
        println!(
            "OPEN    WFD handle -> {status} ({}) negotiated_version={negotiated} handle={handle:?}",
            win32_name(status)
        );
        if status != 0 {
            return Err(format!("WFDOpenHandle refused with {status}").into());
        }

        // Something has to be on the air for the IE to ride on. No information element
        // of our own is attached — that is exactly the request Windows refuses, and the
        // point of this spike is that we are no longer the one making it.
        let publisher = if opts.publisher {
            Some(start_publisher()?)
        } else {
            None
        };

        let enabled = notify(notify_ex, handle, "enable", &Message::enable(opts.port));
        let sink = notify(
            notify_ex,
            handle,
            "set_sink_mode",
            &Message::set_sink_mode(opts.role),
        );

        if enabled == 0 && sink == 0 {
            println!(
                "RESULT  both calls accepted. Scan from a second radio for a DIRECT- BSS \
                 carrying element 0xdd with OUI 50:6f:9a type 0x0a — that, or a phone's \
                 cast picker listing this box, is the proof. This process does not know."
            );
        } else {
            println!("RESULT  refused; see the codes above");
        }

        println!("HOLD    {}s", opts.hold);
        std::thread::sleep(Duration::from_secs(opts.hold));

        if !opts.keep {
            let _ = notify(
                notify_ex,
                handle,
                "set_sink_mode(0)",
                &Message::set_sink_mode(0),
            );
            let _ = notify(notify_ex, handle, "disable", &Message::command(CMD_DISABLE));
        }
        if let Some(publisher) = publisher {
            let _ = publisher.Stop();
        }
        if let Some(close) = resolve(wlanapi, "WFDCloseHandle") {
            // SAFETY: as above; `handle` is the one `WFDOpenHandle` just returned.
            let close: WfdCloseHandle = unsafe { std::mem::transmute(close) };
            // SAFETY: the handle is live and is not used again.
            let status = unsafe { close(handle) };
            println!("CLOSE   WFD handle -> {status}");
        }
        Ok(())
    }

    /// An advertisement with no information elements: the shape `wfd-probe` measured
    /// reaching `Started` from an unpackaged process with no capabilities at all.
    fn start_publisher() -> windows::core::Result<WiFiDirectAdvertisementPublisher> {
        let publisher = WiFiDirectAdvertisementPublisher::new()?;
        let advertisement = publisher.Advertisement()?;
        advertisement.SetIsAutonomousGroupOwnerEnabled(true)?;
        advertisement.SetListenStateDiscoverability(
            WiFiDirectAdvertisementListenStateDiscoverability::Normal,
        )?;
        publisher.StatusChanged(&TypedEventHandler::<
            WiFiDirectAdvertisementPublisher,
            WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
        >::new(|_, args| {
            if let Some(args) = args.as_ref() {
                let status = match args.Status() {
                    Ok(WiFiDirectAdvertisementPublisherStatus::Created) => "Created",
                    Ok(WiFiDirectAdvertisementPublisherStatus::Started) => "Started",
                    Ok(WiFiDirectAdvertisementPublisherStatus::Stopped) => "Stopped",
                    Ok(WiFiDirectAdvertisementPublisherStatus::Aborted) => "Aborted",
                    _ => "?",
                };
                let error = match args.Error() {
                    Ok(WiFiDirectError::Success) => "Success",
                    Ok(WiFiDirectError::RadioNotAvailable) => "RadioNotAvailable",
                    Ok(WiFiDirectError::ResourceInUse) => "ResourceInUse",
                    _ => "?",
                };
                println!("EVENT   publisher status={status} error={error}");
            }
            Ok(())
        }))?;
        publisher.Start()?;
        println!("START   publisher requested (no information elements of our own)");
        Ok(publisher)
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        Err(
            "wfd-sink-provider only does anything on Windows; build it with \
             `nix develop .#windows`"
                .into(),
        )
    }
}
