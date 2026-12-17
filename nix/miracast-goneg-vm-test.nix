# What a source that *insists* on GO negotiation meets (#411).
#
# D35 brings the sink's P2P group up as an autonomous group owner and never implements
# GO negotiation. `miracast-vm` proves that against the Android shape — a source that
# finds a running group and joins it (`p2p_connect <peer> pbc join`). A Windows source
# is documented to do something else: it prefers to be the GO itself and sends a GO
# Negotiation Request at intent 14 (protocol notes §1.8). This check is that source,
# played by a wpa_supplicant that has never seen our code, on a second mac80211_hwsim
# radio in its own network namespace — the same bench as `miracast-vm`.
#
# A sibling check rather than a subtest of `miracast-vm`, because the claims differ.
# That one is "the join path delivers a mirror", and every subtest there builds toward
# one session; this one is "what a negotiating source experiences", and its central
# fact is a two-minute wait on the *source's* side that ends in failure. Folding it in
# would put that wait — and a failure that is not a mirror failure — in front of every
# assertion about the mirror, and a regression in either would read as one in both.
#
# The outcomes #411 listed are all silent from the sink's side — the sink logs that it
# authorised a peer either way — so every assertion about *what happened* is read off
# the source's own supplicant log, at debug level, where the GO Negotiation Response
# status code is visible.
#
# What it shows, pinned here as **current behaviour, not a design we chose**
# (wpa_supplicant 2.12 on both ends):
#
#   1. Our supplicant, already an autonomous GO, answers the GO Negotiation Request at
#      once with status 1, "information currently unavailable", and emits
#      `P2P-GO-NEG-REQUEST <peer> dev_passwd_id=4 go_intent=14`.
#   2. castaway's `WpaEvent::GoNegRequest` arm treats that as a push-button request and
#      runs `WPS_PBC` on the group interface. The registrar arms (`WPS-PBC-ACTIVE`),
#      nobody enrols, and two minutes later it lapses (`WPS-TIMEOUT`). The sink logs
#      "authorising push-button enrolment", indistinguishable from the join path.
#   3. Status 1 tells the source to wait for *us* to start a negotiation. Nothing on our
#      side ever does, so the source sits in listen state for wpa_supplicant's fixed
#      120 s and then reports `P2P-GO-NEG-FAILURE status=-1`. No second group forms on
#      either end, and the sink's group is untouched.
#
# Of #411's three candidate outcomes that is the third — "answers so the source waits" —
# with the wait bounded, and nothing on the sink's side saying so. Whether a real Windows
# source falls back to joining after a status-1 rejection (it can see the GO bit in our
# group capability) is the question this bench cannot answer; the last subtest shows
# only that nothing in the episode stops the *same* source being served once it joins.
{ pkgs, self }:

let
  # The negotiating source: a computer (category 1, like a Windows laptop) that wants to
  # be the group owner at the intent Microsoft documents, and enrols by push-button.
  senderWpaConf = pkgs.writeText "wfd-goneg-sender-wpa.conf" ''
    ctrl_interface=/run/wpa_supplicant-sender
    update_config=0
    device_name=hwsim-windows-shaped
    device_type=1-0050F204-1
    config_methods=virtual_push_button
    p2p_go_intent=14
  '';

  # udhcpc's action script: apply the lease, nothing else (as in miracast-vm).
  udhcpcApply = pkgs.writeShellScript "udhcpc-apply" ''
    case "$1" in
      bound|renew)
        ${pkgs.iproute2}/bin/ip addr replace "$ip/$subnet" dev "$interface"
        ;;
    esac
  '';

  # The least a WFD source has to be for "the sink went on to serve it" to be observable
  # from the source's side: a listener on the RTSP control port that records who dialled.
  # The session itself is `miracast-vm`'s to prove; here it only matters that the sink
  # got as far as dialling.
  rtspProbe = pkgs.writers.writePython3Bin "wfd-rtsp-probe" { } ''
    import socket

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("0.0.0.0", 7236))
    srv.listen(1)
    srv.settimeout(600)
    print("listening on 7236", flush=True)
    conn, peer = srv.accept()
    print("sink dialled from {}:{}".format(*peer), flush=True)
    conn.close()
  '';
in
pkgs.testers.runNixOSTest {
  name = "castaway-miracast-goneg";

  nodes.machine = { config, ... }: {
    imports = [ self.nixosModules.castaway ];

    # Two virtual radios: wlan0 for the sink, wlan1 for the negotiating source.
    boot.kernelModules = [ "mac80211_hwsim" ];

    services.castaway = {
      enable = true;
      package = self.packages.${pkgs.stdenv.hostPlatform.system}.castaway-portable;
      logLevel = "info,castaway=debug,proto_miracast=debug";
      settings = {
        friendly_name = "castaway-vm";
        uuid = "0f8c2e10-0000-4000-8000-0000000c0411";
        interface = config.networking.primaryIPAddress;
        enable.miracast = true;
        miracast = {
          interface = "wlan0";
          freq_mhz = 2437;
        };
      };
    };

    environment.systemPackages = [ pkgs.iw pkgs.wpa_supplicant rtspProbe ];
  };

  testScript = ''
    import re

    def one(pattern, text):
        """`re.search` (multi-line) that says what it was looking for when it finds nothing."""
        found = re.search(pattern, text, re.M)
        assert found, f"nothing matched {pattern!r} in:\n{text}"
        return found

    def stamp(pattern, text):
        """The `-t` timestamp of the first source-log line matching `pattern`."""
        return float(one(r"^(\d+\.\d+): .*" + pattern, text).group(1))

    wcli = "wpa_cli -p /run/wpa_supplicant-sender -i wlan1"

    start_all()

    with subtest("the sink's autonomous group is up before the source arrives"):
        machine.wait_for_unit("castaway.service")
        machine.wait_until_succeeds(
            "journalctl -u castaway --no-pager | grep -q 'P2P group up; we are the group owner'",
            timeout=120,
        )
        machine.wait_until_succeeds(
            "ip -4 -o addr show p2p-wlan0-0 | grep -q 192.168.77.1", timeout=60
        )

    with subtest("a negotiating source discovers the sink"):
        machine.succeed("ip netns add wfdsource")
        phy = machine.succeed("iw dev wlan1 info | awk '/wiphy/ {print \"phy\" $2}'").strip()
        machine.succeed(f"iw phy {phy} set netns name wfdsource")
        machine.succeed("ip netns exec wfdsource ip link set lo up")
        # -d: the GO Negotiation Response's status code is only in the debug log, and it
        # is the one fact that tells #411's outcomes apart. -t: the wait is measured on
        # the source's own clock.
        machine.succeed(
            "ip netns exec wfdsource wpa_supplicant -B -d -t -i wlan1 -D nl80211 "
            "-c ${senderWpaConf} -f /tmp/sender-wpa.log"
        )
        # nixpkgs' wpa_cli client-socket directory; see miracast-vm.
        machine.succeed("mkdir -p /run/wpa_supplicant/client")
        machine.wait_until_succeeds("test -S /run/wpa_supplicant-sender/wlan1", timeout=30)
        source = one(r"^p2p_device_address=(\S+)", machine.succeed(f"{wcli} status")).group(1)
        machine.succeed(f"{wcli} set wifi_display 1")
        # WFD device information: a source (type 0), session available, RTSP on 7236.
        machine.succeed(f"{wcli} wfd_subelem_set 0 000600101c440032")
        machine.succeed(f"{wcli} p2p_find")
        peer = machine.wait_until_succeeds(f"{wcli} p2p_peers | grep -m1 :", timeout=90).strip()
        info = machine.wait_until_succeeds(f"{wcli} p2p_peer {peer}", timeout=30)
        assert "castaway-vm#miracast" in info, info
        machine.succeed(f"{wcli} p2p_stop_find")
        machine.succeed(
            "ip netns exec wfdsource sh -c 'wfd-rtsp-probe >/tmp/rtsp-probe.log 2>&1 &'"
        )
        machine.wait_until_succeeds("grep -q 'listening on 7236' /tmp/rtsp-probe.log", timeout=30)

    with subtest("the source negotiates at intent 14, and the GoNegRequest arm is reached"):
        # The Windows shape: no `join`, so wpa_supplicant sends a GO Negotiation Request.
        machine.succeed(f"{wcli} p2p_connect {peer} pbc go_intent=14")
        # Our supplicant hears it as exactly what it is — push-button (password id 4) at
        # intent 14 — and hands it to the arm #411 says nothing had ever reached…
        machine.wait_until_succeeds(
            "journalctl -u castaway-wpa --no-pager "
            f"| grep -q 'P2P-GO-NEG-REQUEST {source} dev_passwd_id=4 go_intent=14'",
            timeout=90,
        )
        # …which answers it the way it answers a joining peer.
        machine.wait_until_succeeds(
            "journalctl -u castaway --no-pager "
            f"| grep -q 'authorising push-button enrolment peer={source}'",
            timeout=30,
        )

    with subtest("CURRENT BEHAVIOUR (#411): an autonomous GO tells a negotiator 'not ready'"):
        # Status 1 is P2P_SC_FAIL_INFO_CURRENTLY_UNAVAILABLE, wpa_supplicant's answer to a
        # request from a peer nobody ran `p2p_connect` for. Not "both want intent 15" (9),
        # not a refusal (11): it tells the source the *sink* will come back and negotiate
        # once it is ready.
        machine.wait_until_succeeds(
            "grep -q 'GO Negotiation rejected: status 1' /tmp/sender-wpa.log", timeout=30
        )
        machine.succeed(
            "grep -q 'Wait for the peer to become ready for GO Negotiation' /tmp/sender-wpa.log"
        )
        # The authorisation went to the group interface's registrar, which a source
        # waiting to *negotiate* never asks for.
        machine.succeed(
            "journalctl -u castaway-wpa --no-pager | grep -q 'p2p-wlan0-0: WPS-PBC-ACTIVE'"
        )

    with subtest("CURRENT BEHAVIOUR (#411): nothing becomes ready, and the source gives up"):
        # Nothing on our side ever starts that negotiation, so the source waits out
        # wpa_supplicant's own constant (p2p_go_neg.c, `eloop_register_timeout(120, …)`)
        # and fails. The peer's constant, not ours, so it is waited out, not parameterised.
        machine.wait_until_succeeds(
            "grep -q 'P2P-GO-NEG-FAILURE' /tmp/sender-wpa.log", timeout=200
        )
        source_log = machine.succeed("cat /tmp/sender-wpa.log")
        failure = one(r"^.*P2P-GO-NEG-FAILURE.*$", source_log).group(0)
        print(failure)
        assert "P2P-GO-NEG-FAILURE status=-1" in failure, failure
        assert "Timeout on waiting peer to become ready for GO Negotiation" in source_log
        waited = stamp("P2P-GO-NEG-FAILURE", source_log) - stamp(
            "GO Negotiation rejected: status 1", source_log
        )
        print(f"the source waited {waited:.1f}s for a negotiation that never came")
        assert 115 <= waited <= 130, f"expected wpa_supplicant's 120 s wait, measured {waited:.1f}s"
        # One request, one rejection: the source does not re-send while it waits, so the
        # sink hears about this exactly once.
        sent = source_log.count("P2P: Sending GO Negotiation Request")
        assert sent == 1, f"{sent} GO Negotiation Requests sent"
        # No second outcome hiding behind the first: no group on the source…
        assert "P2P-GO-NEG-SUCCESS" not in source_log
        assert "P2P-GROUP-STARTED" not in source_log
        machine.fail("ip netns exec wfdsource ip -o link | grep -q 'p2p-wlan1-'")
        # …and no second group on the sink, whose first is still the one it serves.
        links = machine.succeed("ip -o link | grep -o 'p2p-wlan0-[0-9]*' | sort -u").split()
        assert links == ["p2p-wlan0-0"], links

    with subtest("CURRENT BEHAVIOUR (#411): the authorisation lapses having enrolled nobody"):
        # The registrar's walk time is also two minutes; it closes with no enrollee ever
        # seen. Waited for here so the join below cannot pass for a late success of this.
        machine.wait_until_succeeds(
            "journalctl -u castaway-wpa --no-pager | grep -q 'p2p-wlan0-0: WPS-TIMEOUT'",
            timeout=60,
        )
        wpa = machine.succeed("journalctl -u castaway-wpa --no-pager -o cat")
        assert "WPS-ENROLLEE-SEEN" not in wpa, wpa
        assert "AP-STA-CONNECTED" not in wpa, wpa
        # And the sink said so: still running, and exactly one Miracast warning, the one
        # that names this failure. It used to log only the line a successful join logs.
        machine.succeed("systemctl is-active castaway.service")
        warnings = machine.succeed(
            "journalctl -u castaway --no-pager | grep proto_miracast "
            "| grep -E ' (WARN|ERROR) ' || true"
        ).strip().splitlines()
        assert len(warnings) == 1 and "asked to negotiate a P2P group" in warnings[0], warnings

    with subtest("the group survived: the same source, joining, is served"):
        # What this bench cannot settle is whether Windows falls back to joining. What it
        # can settle is that nothing in the episode above stands in the way if it does.
        #
        # A *fresh* sighting, not just a listing. The source's entry for the sink dates
        # from the first find, two minutes ago, and was only kept alive by the
        # negotiation that just failed; `p2p_peers` lists it at once, so waiting on the
        # listing let the join go out before the new find had heard the sink again. Two
        # of six scheduled runs (2026-12-15, -16) then saw the sink authorise the
        # enrolment and the source never start WPS. `age=` is seconds since last heard.
        machine.succeed(f"{wcli} p2p_find")
        machine.wait_until_succeeds(
            f"{wcli} p2p_peer {peer} | grep -Eq '^age=[0-2]$'", timeout=60
        )

        def joined():
            """The source's group interface, or None after 45 s."""
            machine.succeed(f"{wcli} p2p_connect {peer} pbc join")
            try:
                return machine.wait_until_succeeds(
                    "ip netns exec wfdsource ip -o link | grep -o 'p2p-wlan1-[0-9]*' | head -n1",
                    timeout=45,
                ).strip()
            except Exception:
                # The source's own log is the only witness to why; the sink's side of
                # a stalled join looks identical to a good one. Print it before
                # anything else happens to it.
                print(machine.succeed("tail -n 200 /tmp/sender-wpa.log"))
                return None

        # One retry, from a cancelled state, so a source-side stall is recorded in the log
        # above rather than ending the run; a second stall still fails.
        group_iface = joined()
        if group_iface is None:
            machine.succeed(f"{wcli} p2p_cancel || true")
            machine.succeed(f"{wcli} p2p_find")
            machine.wait_until_succeeds(
                f"{wcli} p2p_peer {peer} | grep -Eq '^age=[0-2]$'", timeout=60
            )
            group_iface = joined()
        assert group_iface, "the source never brought up a group interface, twice"
        machine.wait_until_succeeds(
            f"wpa_cli -p /run/wpa_supplicant-sender -i {group_iface} status "
            "| grep -q wpa_state=COMPLETED",
            timeout=60,
        )
        machine.succeed(
            f"ip netns exec wfdsource ${pkgs.busybox}/bin/udhcpc "
            f"-i {group_iface} -n -q -t 20 -T 2 -s ${udhcpcApply}"
        )
        # The sink found the peer by its own sweep and dialled its RTSP port.
        machine.wait_until_succeeds("grep -q 'sink dialled' /tmp/rtsp-probe.log", timeout=60)
  '';
}
