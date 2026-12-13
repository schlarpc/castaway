# Miracast over Infrastructure ([MS-MICE]) against a source we did not write (#412).
#
# Every other Miracast test drives our sink with a source of ours: `miracast-vm`'s Python
# `wfd-source` hand-rolls the transport stream, and `tests/mice_control.rs` reimplements
# the 7250 hand-off in miniature. gnome-network-displays (GND) is a real, maintained,
# independent MICE *source*: it finds sinks by browsing Avahi for `_display._tcp`, sends
# SOURCE_READY to TCP 7250, and serves WFD from a `GstRTSPServer` with a real H.264
# encoder behind it. No beacon and no P2P are involved at all — GND's mDNS discovery goes
# beyond [MS-MICE] §1.3, which is exactly what makes it usable on two ordinary VMs on a
# bridge, with no radio and no hwsim.
#
# What this can and cannot say, so nobody reads more into a green run than is there:
#
# - GND is **not a Windows oracle**. Its RTSP half is GStreamer's, so #257's `microsoft_*`
#   parameters and #411's intent-14 negotiation stay untested here.
# - It never sends SESSION_REQUEST; a bare SOURCE_READY is the whole hand-off. That is the
#   path `mice.rs` takes from `Fresh` to `Project`, and this test is what verifies it.
# - GND's own provider binds 7250 too (an `XXX:` stub handler), so source and sink must be
#   on different hosts — which they are here anyway.
#
# The pictures. GND encodes a real screen, so this is the first test that can say
# something about what the sink delivers rather than how much of it: the null pipeline
# keeps a copy of every access unit it is handed (`CASTAWAY_DUMP_VIDEO`), ffmpeg —
# a decoder that has never seen our demuxer — decodes it, and the decoded colour has to
# be the colour the source's screen was painted. Two premises are checked on the way, so
# a failure names its end: the screen itself (grim, on the source) and the wire (a packet
# capture on the sink's RTP port, decoded the same way). The sink's own keyframe flag is
# checked against ffmpeg's count of the same stream.
#
# GND 0.99 needed four things done around it to run headless, each explained where it is
# done: a graphical session for the portal, its stream binary placed where its daemon
# hard-codes it, a test pattern that damages the screen every frame, and no AAC encoder —
# which makes this a video-only source; see `gndStreamVideoOnly`. GND itself is unpatched.
{ pkgs, self }:

let
  gnd = pkgs.gnome-network-displays;

  # GND's stream process, unmodified, with the AAC encoder taken out of its GStreamer
  # plugin set — which makes this a **video-only** source, deliberately. GND 0.99's
  # audio capture cannot run in this VM:
  #
  # - `nd_pulseaudio_async_initable_init_async` starts libpulse's threaded mainloop and
  #   then calls `pa_context_connect` without taking the mainloop lock, so the mainloop
  #   thread races the caller for the socket client's event and libpulse aborts the
  #   process: `Assertion 'c->defer_event == e' failed at pulsecore/socket-client.c:170`
  #   over the unix socket (two runs, pipewire-pulse socket-activated and pre-started),
  #   and `Assertion 'c->io_event == e' failed at …:181` over loopback TCP (one run).
  # - With no PulseAudio server the connect fails cleanly, but `nd-stream` keeps the
  #   failed client and asserts on it (`nd_pulseaudio_get_source: assertion failed:
  #   (self->context != NULL)`) as soon as a sink negotiates audio, which ours does.
  #
  # With no AAC encoder present GND selects a profile with `ELEMENT_AUDIO_NONE`
  # (`wfd-media-factory.h`) and never asks for an audio source, so the only casualty is
  # audio — and audio over MICE goes untested here. The flags below are the nixpkgs
  # wrapper's own, with gst-plugins-bad swapped for a copy lacking `libgstfdkaac.so`;
  # GND's code is untouched.
  badWithoutAac = pkgs.runCommand "gst-plugins-bad-without-aac" { } ''
    mkdir -p $out/lib/gstreamer-1.0
    for plugin in ${pkgs.gst_all_1.gst-plugins-bad}/lib/gstreamer-1.0/*; do
      case "$(basename "$plugin")" in
        libgstfdkaac.so | libgstfaac.so) ;;
        *) ln -s "$plugin" $out/lib/gstreamer-1.0/ ;;
      esac
    done
  '';
  schemas = p: "${p}/share/gsettings-schemas/${p.name}";
  gndStreamVideoOnly =
    pkgs.runCommand "gnome-network-displays-stream-video-only" { nativeBuildInputs = [ pkgs.makeBinaryWrapper ]; } ''
      makeWrapper ${gnd}/libexec/.gnome-network-displays-stream-wrapped $out \
        --inherit-argv0 \
        --prefix GIO_EXTRA_MODULES : ${pkgs.dconf.lib}/lib/gio/modules \
        --prefix GIO_EXTRA_MODULES : ${pkgs.glib-networking}/lib/gio/modules \
        --set GDK_PIXBUF_MODULE_FILE ${pkgs.librsvg}/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache \
        --set-default XDG_DATA_DIRS /usr/local/share/:/usr/share/ \
        --prefix XDG_DATA_DIRS : ${schemas pkgs.gsettings-desktop-schemas}:${schemas pkgs.gtk4}:${schemas pkgs.pipewire} \
        --prefix XDG_DATA_DIRS : ${gnd}/share \
        --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${
          # `.out` because a bare `gstreamer` is its `bin` output, which has no plugins.
          pkgs.lib.makeSearchPath "lib/gstreamer-1.0" (map (p: p.out) (with pkgs.gst_all_1; [
            gstreamer
            gst-plugins-base
            gst-plugins-good
            badWithoutAac
            gst-plugins-ugly
            gst-rtsp-server
            pkgs.pipewire
          ]))
        }
    '';

  # The source's screen: one solid colour, so a decoded frame can be checked against a
  # number rather than looked at. Not grey and not a primary, so a swapped chroma plane
  # or a range mix-up moves it visibly.
  screenRgb = {
    r = 32;
    g = 128;
    b = 224;
  };
  screenHex = pkgs.lib.concatMapStrings (c: pkgs.lib.fixedWidthString 2 "0" (pkgs.lib.toLower (pkgs.lib.toHexString c))) [
    screenRgb.r
    screenRgb.g
    screenRgb.b
  ];

  # GND has no way to stream anything but a screen: `nd-stream` asks the
  # xdg-desktop-portal ScreenCast interface for one and reads it with `pipewiresrc`.
  # Headless, that means a compositor with no display (sway on wlroots' headless backend,
  # software-rendered because the VM has no GPU) and a portal backend that answers
  # without asking anybody (xdg-desktop-portal-wlr with `chooser_type = none`, below).
  # The `exec` hands WAYLAND_DISPLAY to the user manager and the D-Bus activation
  # environment, which is where the D-Bus-activated portal backend gets it from, and
  # only then declares a graphical session: xdg-desktop-portal.service is
  # `Requisite=graphical-session.target`, so with no session the portal refuses to
  # start at all and GND's stream dies at "Failed to create screencast session".
  #
  # What is on the screen is a GStreamer test pattern in a fullscreen window, not a
  # wallpaper, because xdg-desktop-portal-wlr only produces a frame when the output is
  # damaged. A solid `bg` is painted once, and then the cast is GND's `intervideosrc`
  # repeating black filler for want of input — measured: 445 access units that decoded
  # cleanly to (0, 0, 0) on one run, and no datagrams at all on the next. `waylandsink`
  # commits a fresh buffer every frame, so there is always damage and the picture stays
  # one known colour. BGRx end to end, so the screen's pixels are exactly `screenRgb`.
  screenPattern = pkgs.writeShellScript "screen-pattern" ''
    export GST_PLUGIN_SYSTEM_PATH_1_0=${
      pkgs.lib.makeSearchPath "lib/gstreamer-1.0" (map (p: p.out) (with pkgs.gst_all_1; [
        gstreamer
        gst-plugins-base
        gst-plugins-bad
      ]))
    }
    exec ${pkgs.gst_all_1.gstreamer.bin}/bin/gst-launch-1.0 -q \
      videotestsrc is-live=true pattern=solid-color foreground-color=0xff${screenHex} \
      ! video/x-raw,format=BGRx,width=1280,height=720,framerate=30/1 \
      ! waylandsink fullscreen=true
  '';
  swayConfig = pkgs.writeText "gnd-sway.conf" ''
    output HEADLESS-1 resolution 1280x720
    exec ${pkgs.dbus}/bin/dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP && ${pkgs.systemd}/bin/systemctl --user start headless-session.target
    exec ${screenPattern}
  '';

  # Every command on the source runs as the logged-in user against their session bus,
  # because that is where GND lives: the daemon owns a session-bus name and starts each
  # stream as a transient unit of the *user* systemd manager.
  asUser = "sudo -u alice env XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus";
  manager = "org.gnome.NetworkDisplays.Manager /org/gnome/NetworkDisplays/Manager org.gnome.NetworkDisplays.Manager";

  # A per-frame 1x1 average of every decoded picture, as RGB bytes. ffmpeg's `area`
  # scaler averages the whole frame into the one pixel.
  decodeScript = pkgs.writeShellScript "decode-mirror" ''
    set -eu
    dump=$1
    out=$2
    ${pkgs.ffmpeg-headless}/bin/ffprobe -v error -show_frames \
      -show_entries frame=key_frame,pict_type,width,height -of csv=p=0 "$dump" > "$out/frames.csv"
    ${pkgs.ffmpeg-headless}/bin/ffmpeg -v error -nostdin -i "$dump" \
      -vf scale=1:1:flags=area -pix_fmt rgb24 -f rawvideo "$out/means.rgb" 2> "$out/decode-errors.log"
  '';

  # The transport stream as it crossed the wire, from a packet capture on the sink's RTP
  # port: Ethernet, IPv4, UDP and the RTP header stripped, payloads concatenated.
  # Decoding this beside what the sink delivered splits a bad picture between the two
  # ends — the source sent it so, or the sink made it so.
  rtpToTs = pkgs.writers.writePython3 "rtp-to-ts" { } ''
    import struct
    import sys

    with open(sys.argv[1], "rb") as f:
        data = f.read()
    out = bytearray()
    at = 24  # pcap global header
    while at + 16 <= len(data):
        incl = struct.unpack_from("<I", data, at + 8)[0]
        frame = data[at + 16:at + 16 + incl]
        at += 16 + incl
        if len(frame) < 14 or frame[12:14] != bytes([8, 0]):
            continue
        ip = frame[14:]
        udp = ip[(ip[0] & 0x0F) * 4:]
        rtp = udp[8:]
        if len(rtp) < 12 or rtp[0] >> 6 != 2:
            continue
        head = 12 + 4 * (rtp[0] & 0x0F)
        if rtp[0] & 0x10:
            head += 4 + 4 * struct.unpack_from(">H", rtp, head + 2)[0]
        out += rtp[head:]
    with open(sys.argv[2], "wb") as f:
        f.write(out)
  '';
in
pkgs.testers.runNixOSTest {
  name = "castaway-mice-gnd";

  nodes = {
    panel = { config, ... }: {
      imports = [ self.nixosModules.castaway ];
      services.castaway = {
        enable = true;
        # The portable build: the null pipeline's journal lines and its video dump are
        # what the media assertions read.
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.castaway-portable;
        logLevel = "info,castaway=debug,proto_miracast=debug,pipeline=debug";
        settings = {
          friendly_name = "castaway-vm";
          uuid = "0f8c2e10-0000-4000-8000-0000000c0412";
          interface = config.networking.primaryIPAddress;
          # Miracast with infrastructure on — the default, pinned so a defaults change
          # cannot hollow this test out — and *no radio at all*. The Wi-Fi Direct backend
          # retries for a wpa_supplicant that will never have a wlan0; MICE has to stand on
          # its own beside it, which is the whole case for it on a box whose card cannot
          # do P2P.
          enable.miracast = true;
          miracast.infrastructure = true;
        };
      };
      # StateDirectory, so writable under DynamicUser and ProtectSystem=strict.
      systemd.services.castaway.environment.CASTAWAY_DUMP_VIDEO = "/var/lib/castaway/mirror.h264";
      environment.systemPackages = [ pkgs.ffmpeg-headless pkgs.tcpdump ];
      virtualisation.memorySize = 1536;
      # Two module behaviours that cost a radio-less box minutes before castaway starts,
      # switched off here because neither is what this test is about (the measurement is
      # its own issue). `castaway.service` is ordered after `castaway-wpa.service`, which
      # waits on a `wlan0` device that this VM will never have: castaway came up 318 s
      # after boot, at the device job's timeout. And enabling Miracast turns on
      # systemd-networkd for the group interface beside scripted networking, so
      # `network-online.target` waits out networkd-wait-online's 120 s first. The
      # Wi-Fi Direct backend still runs and still retries for a supplicant; MICE beside
      # it is what is under test.
      systemd.services.castaway-wpa.enable = pkgs.lib.mkForce false;
      systemd.network.wait-online.enable = false;
    };

    source = { ... }: {
      # Our sink dials GND's RTSP server on 7236; GND's own RTP goes out to us.
      networking.firewall.enable = false;
      networking.hostName = "gnd";

      # GND browses and resolves through avahi-daemon; it has no mDNS of its own.
      services.avahi.enable = true;

      users.users.alice = {
        isNormalUser = true;
        uid = 1000;
        # A user manager and a session bus from boot, with nobody logged in: everything
        # GND needs is a user service.
        linger = true;
      };

      # The screencast plumbing (see `swayConfig`). PipeWire carries the frames from the
      # compositor to GND's `pipewiresrc`. No PulseAudio server: with one, GND's audio
      # client aborts the stream process (see `gndStreamVideoOnly`); without one its
      # connect fails cleanly and, with no AAC encoder, nothing asks for it again.
      services.pipewire = {
        enable = true;
        pulse.enable = false;
        wireplumber.enable = true;
      };
      xdg.portal = {
        enable = true;
        wlr = {
          enable = true;
          settings.screencast = {
            # The one setting that makes this headless: no chooser dialog, just this
            # output. Without it the portal waits for a human to pick a screen.
            chooser_type = "none";
            output_name = "HEADLESS-1";
            max_fps = 30;
          };
        };
        config.common.default = "wlr";
      };

      systemd.user.services.sway-headless = {
        description = "headless sway, the screen GND casts";
        wantedBy = [ "default.target" ];
        unitConfig.ConditionUser = "alice";
        environment = {
          WLR_BACKENDS = "headless";
          WLR_RENDERER = "pixman";
          WLR_LIBINPUT_NO_DEVICES = "1";
          XDG_CURRENT_DESKTOP = "sway";
        };
        # `sh` because sway runs `exec` lines through it, and a unit's PATH has none.
        path = [ pkgs.bash ];
        serviceConfig.ExecStart = "${pkgs.sway}/bin/sway --config ${swayConfig}";
      };

      # What a display manager's session would provide: graphical-session.target, bound
      # to something that can be started (the target itself refuses a manual start).
      systemd.user.targets.headless-session = {
        description = "the headless sway session";
        bindsTo = [ "graphical-session.target" ];
        wants = [ "graphical-session-pre.target" ];
        after = [ "graphical-session-pre.target" ];
      };

      systemd.user.services.gnd-daemon = {
        description = "gnome-network-displays daemon";
        wantedBy = [ "default.target" ];
        unitConfig.ConditionUser = "alice";
        serviceConfig.ExecStart = "${gnd}/bin/gnome-network-displays-daemon";
      };

      # GND 0.99's daemon starts each stream as `/usr/libexec/gnome-network-displays-stream`,
      # a path hard-coded in `nd-systemd-helpers.c` rather than taken from its own
      # libexecdir, so on NixOS `StartStream` fails at exec (status 203). Putting the
      # binary where GND looks is the environment's job, not a patch to GND — and the
      # binary put there is the video-only wrapper (see `gndStreamVideoOnly`).
      systemd.tmpfiles.rules = [
        "L+ /usr/libexec/gnome-network-displays-stream - - - - ${gndStreamVideoOnly}"
      ];

      # The stream process is a transient unit the daemon asks the user manager for, so
      # its environment is the manager's: this is the only way to turn its logging up.
      systemd.user.settings.Manager.DefaultEnvironment = "G_MESSAGES_DEBUG=all GST_DEBUG=2";

      environment.systemPackages = [ gnd pkgs.avahi pkgs.grim ];
      virtualisation.memorySize = 2048;
      virtualisation.cores = 2;
    };
  };

  testScript = { nodes, ... }: ''
    import json
    import re

    def one(pattern, text):
        """`re.search` that says what it was looking for when it finds nothing."""
        found = re.search(pattern, text)
        assert found, f"nothing matched {pattern!r} in:\n{text}"
        return found

    def displays():
        out = source.succeed(
            "${asUser} busctl --user --json=short get-property ${manager} Displays"
        )
        return [
            {k: v["data"] for k, v in d.items()} for d in json.loads(out)["data"]
        ]

    def gnd_journal():
        return source.succeed("journalctl --no-pager _UID=1000")

    source_ip = "${nodes.source.networking.primaryIPAddress}"

    start_all()

    with subtest("the sink serves MICE with no radio in the box"):
        panel.wait_for_unit("castaway.service")
        panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -q 'miracast: also serving over infrastructure'",
            timeout=180,
        )
        # Listening, checked without connecting: `wait_for_open_port` would open a control
        # channel of its own, and the sink would log it as a source.
        panel.wait_until_succeeds("ss -ltnH 'sport = :7250' | grep -q LISTEN", timeout=30)

    with subtest("the source's session comes up: compositor, portal, GND"):
        source.wait_for_unit("user@1000.service")
        source.wait_until_succeeds(
            "${asUser} systemctl --user is-active gnd-daemon.service", timeout=60
        )
        source.wait_until_succeeds(
            "${asUser} systemctl --user show-environment | grep -q WAYLAND_DISPLAY",
            timeout=60,
        )
        source.wait_until_succeeds(
            "${asUser} systemctl --user is-active graphical-session.target", timeout=60
        )

    with subtest("the source's screen is the colour the pictures are checked against"):
        # The premise of the decode check, taken on the source with a capture tool that
        # is not GND, so a wrong colour at the end is the sink's and not the compositor's.
        wayland = one(
            r"WAYLAND_DISPLAY=(\S+)",
            source.succeed("${asUser} systemctl --user show-environment"),
        ).group(1)
        want = (${toString screenRgb.r}, ${toString screenRgb.g}, ${toString screenRgb.b})

        def grab():
            source.succeed(f"${asUser} WAYLAND_DISPLAY={wayland} grim -t ppm /tmp/screen.ppm")
            return tuple(
                int(v)
                for v in source.succeed("tail -c 3 /tmp/screen.ppm | od -An -tu1").split()
            )

        # The pattern window maps a moment after the compositor does.
        seen = grab()
        for _ in range(60):
            if seen == want:
                break
            source.sleep(1)
            seen = grab()
        print(f"the source's screen reads {seen}")
        assert seen == want, (
            f"the source's own screen is {seen}, so the decode check below could not pass"
        )

    with subtest("a third party resolves our _display._tcp record"):
        # avahi, not GND, so a failure here says "the record" rather than "GND".
        # [MS-MICE] §3.1.3: port 7250 and a container_id TXT.
        browsed = source.wait_until_succeeds(
            "avahi-browse -rpt _display._tcp | grep '^=' | grep castaway-vm", timeout=60
        )
        print(browsed)
        assert ";7250;" in browsed, browsed
        assert "container_id=0f8c2e10-0000-4000-8000-0000000c0412" in browsed, browsed

    with subtest("GND lists the sink as a MICE display"):
        sink = None
        for _ in range(60):
            found = [d for d in displays() if "castaway-vm" in d.get("display-name", "")]
            if found:
                sink = found[0]
                break
            source.sleep(1)
        assert sink is not None, f"GND never listed the sink:\n{gnd_journal()}"
        print(sink)
        # 4 is ND_SINK_PROTOCOL_WFD_MICE in GND 0.99's `nd-sink.h`. Its D-Bus interface
        # XML still documents 2, from before three internal protocols were put in front
        # of the real ones; the property carries the enum, so the header is the truth.
        assert sink["protocol"] == 4, sink

    with subtest("GND hands off over 7250 and we dial its RTSP server"):
        panel.succeed(
            "tcpdump -i eth1 -U -w /tmp/wire.pcap 'udp dst port 1028' >/tmp/tcpdump.log 2>&1 &"
        )
        panel.wait_until_succeeds("grep -q listening /tmp/tcpdump.log", timeout=30)
        unit = json.loads(source.succeed(
            f"${asUser} busctl --user --json=short call ${manager} StartStream s {sink['uuid']}"
        ))["data"][0]
        print(f"GND started {unit}")
        panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager "
            f"| grep 'mice: a source opened the control channel' | grep -q 'peer={source_ip}:'",
            timeout=90,
        )
        projecting = panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -m1 'mice: projecting over infrastructure'",
            timeout=30,
        )
        print(projecting)
        # The RTSP port GND's SOURCE_READY template carries (0x1C44), and its friendly
        # name: the host name, which GND sends with a byte-order mark in front.
        assert ":7236" in projecting, projecting
        assert "gnd" in projecting, projecting
        # GND prefixes its name with a UTF-16 byte-order mark; it is not part of the name,
        # and the panel used to show it.
        assert "feff" not in projecting.lower(), projecting

    with subtest("M1 to M7 against GStreamer's RTSP server, and a mirror starts"):
        panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -q 'WFD session opened'", timeout=60
        )
        started = panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -m1 'mirroring started'", timeout=60
        )
        print(started)
        panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -q 'null pipeline: MIRROR begin'",
            timeout=30,
        )
        source.wait_until_succeeds(
            "journalctl --no-pager _UID=1000 | grep -q 'NdWFDMiceSink: Got play request from client'",
            timeout=30,
        )

    with subtest("frames flow for a while"):
        # Long enough for several GOPs at whatever interval x264 picks, short enough
        # that the dump stays small.
        source.sleep(15)

    with subtest("GND stops the stream and the session ends without error"):
        source.succeed(f"${asUser} busctl --user call ${manager} StopStream s {unit}")
        ended = panel.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -m1 'encoded video source ended'",
            timeout=60,
        )
        print(ended)
        closed = panel.succeed(
            "journalctl -u castaway --no-pager | grep -m1 'miracast: media plane closed'"
        )
        print(closed)
        # What the sink sees is the RTSP connection closing, not a TEARDOWN: GND's stream
        # process aborts on its way out (`pa_context_get_state` on the PulseAudio client
        # that never connected, in `nd_pulseaudio_unload`). Either way the session has to
        # end cleanly on our side — no error from the control channel it came in on.
        panel.fail(
            "journalctl -u castaway --no-pager "
            f"| grep 'mice: the control channel ended' | grep -q 'peer={source_ip}:'"
        )

    with subtest("the sink flagged keyframes, and a source's stream opens on one"):
        frames = int(one(r"frames=(\d+)", ended).group(1))
        keyframes = int(one(r"keyframes=(\d+)", ended).group(1))
        first = one(r"first_keyframe=(\S+)", ended).group(1)
        assert frames > 0, ended
        assert keyframes > 0, f"the sink delivered {frames} frames and flagged none:\n{ended}"
        assert first == "Some(true)", f"the first access unit was not flagged a keyframe:\n{ended}"

    def rgb_means(path):
        """The per-picture 1x1 averages `decodeScript` wrote, as (r, g, b) tuples."""
        raw = [int(v) for v in panel.succeed(f"od -An -v -tu1 {path}").split()]
        return [tuple(raw[i:i + 3]) for i in range(0, len(raw) - 2, 3)]

    want = (${toString screenRgb.r}, ${toString screenRgb.g}, ${toString screenRgb.b})

    def is_screen(p):
        # 4:2:0 and limited-range YUV both ways cost a code value or two; a swapped
        # plane or a wrong matrix costs tens.
        return all(abs(a - b) <= 8 for a, b in zip(p, want))

    def judge(what, pictures):
        """Assert `pictures` settle on the screen and stay there; return the lead-in.

        A cast opens on black: until PipeWire hands GND its first captured frame, its
        `intervideosrc` sends filler, and that is on the wire (measured: the first
        pictures of the wire decode to (0, 0, 0), then the screen). So the judgement is
        on the steady state — from the first picture of the screen on, all but a
        sliver must be the screen — plus a bound on how long the lead-in may be.
        """
        first = next((i for i, p in enumerate(pictures) if is_screen(p)), None)
        assert first is not None, (
            f"{what}: no picture is the source's screen {want}: "
            f"{pictures[:5]} ... {pictures[-5:]}"
        )
        steady = pictures[first:]
        off = [p for p in steady if not is_screen(p)]
        print(f"{what}: {len(pictures)} pictures, {first} before the screen, "
              f"{len(off)} off it after; last {pictures[-1]}")
        assert first <= len(pictures) // 4, (
            f"{what}: {first} of {len(pictures)} pictures passed before the screen appeared"
        )
        assert len(off) <= len(steady) // 20, (
            f"{what}: {len(off)} of {len(steady)} pictures left the screen {want}: {off[:5]}"
        )
        return first

    with subtest("the source sent its screen: the wire decodes to the screen's colour"):
        # The second premise, read off the wire rather than out of the sink, so a bad
        # picture below is split cleanly between the two ends.
        panel.succeed("pkill -INT tcpdump; sleep 1")
        panel.succeed(
            "mkdir -p /tmp/wire && ${rtpToTs} /tmp/wire.pcap /tmp/wire/stream.ts "
            "&& ${decodeScript} /tmp/wire/stream.ts /tmp/wire"
        )
        wire = rgb_means("/tmp/wire/means.rgb")
        assert wire, "nothing decodable crossed the wire; this is the source, not the sink"
        judge("on the wire", wire)

    with subtest("what the sink delivered decodes, and it is the source's screen"):
        # The assertion #412 is about: not a count of access units, but that an H.264
        # decoder we did not write turns what the sink handed its pipeline into the
        # picture the source was showing.
        panel.succeed("mkdir -p /tmp/decoded && ${decodeScript} /var/lib/castaway/mirror.h264 /tmp/decoded")
        rows = [r.split(",") for r in panel.succeed("cat /tmp/decoded/frames.csv").split()]
        print(f"ffmpeg decoded {len(rows)} pictures from {frames} delivered access units")
        errors = panel.succeed("cat /tmp/decoded/decode-errors.log").strip()
        print(f"decoder errors: {errors or 'none'}")
        pixels = rgb_means("/tmp/decoded/means.rgb")
        assert rows, "ffmpeg decoded nothing at all from what the sink delivered"
        assert len(rows) >= frames * 0.9, (
            f"only {len(rows)} of {frames} access units decoded to a picture"
        )
        # Errors are reported, not asserted: a frame the pipeline was too busy to take is
        # dropped by design (ground rule 4), and the decoder is entitled to complain about
        # the reference it then lacks. The colour of the pictures is the judgement.
        judge("delivered", pixels)

    with subtest("the sink's keyframe flag agrees with the decoder"):
        # `keyframe` is set by the sink's own parse of the coded video (an IDR NAL in the
        # access unit), and the real pipeline starts decoding from it. Counted against
        # the pictures ffmpeg itself marks as keyframes in the same bytes.
        decoded_keys = sum(1 for r in rows if r[0] == "1")
        print(f"keyframes: sink flagged {keyframes}, ffmpeg found {decoded_keys}")
        assert decoded_keys == keyframes, (
            f"the sink flagged {keyframes} keyframes; ffmpeg found {decoded_keys}"
        )
  '';
}
