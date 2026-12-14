# deckjack

Use your Steam Deck as a USB controller on a PC. Connect as either a "Steam Deck Controller" or a "generic gamepad". Works on Linux (should work on Windows/MacOS, untested!).

Launch **DeckJack** from your Steam library in Game Mode and plug the Deck into
your PC with a USB-C data cable. Your PC sees the Deck's **own controller**,
just as if it were a Steam Deck controller plugged in over USB: sticks,
trackpads, gyro, all four back buttons and haptics. Steam on the PC
recognises it and gives you full Steam Input. When you quit, the Deck's USB
port goes back to normal.

![Status screen](docs/status-screen.png)

## Two modes

| Library entry | What the PC sees | Use it when |
|---|---|---|
| **DeckJack** (clone) | Valve `28de:1205` "Steam Deck Controller" | Default. Steam on the PC handles everything: trackpads, gyro, paddles, rumble. |
| **DeckJack Generic** | A plain HID gamepad (`1209:0001`) | The PC has no Steam, or a game wants an ordinary controller. The gamepad comes from your Steam Input layout on the Deck. |

## How it works

**Getting the port into device mode.** The Deck's USB-C controller (AMD
dwc3, PCI `1022:163a`) can act as a USB *device*, but only when the BIOS is
set to DRD. Even then the kernel sometimes binds it to the host-only
`xhci_hcd` driver. deckjack moves it to `dwc3-pci` while it runs and puts it
back afterwards. Credit to [deckjoy](https://github.com/Lucaber/deckjoy) for
working this out.

**Clone mode.** deckjack reads the real controller's USB identity and HID
report descriptors from sysfs, then rebuilds the same three-interface device
(mouse, keyboard, Valve vendor interface) with the kernel's USB gadget
framework and FunctionFS. Three threads each wait on exactly one thing:

```
Deck controller ─hidraw─▶ reader ─▶ latest report ─▶ writer ─▶ USB IN endpoint ─▶ PC (polls at 1 kHz)
                 ◀─ioctl── control ◀─────────── ep0 (USB control requests) ◀────────────── PC
```

- **reader:** forwards the Deck's 64-byte state reports byte for byte.
- **control:** answers the PC's control requests. Feature reports (serial,
  settings, haptic and rumble commands) are relayed to the real controller,
  so rumble from the PC plays on the Deck's haptics. Commands that could harm
  the controller are acknowledged but never forwarded: factory reset,
  recalibration, changing the serial, power off, and turning lizard mode
  back on. See `deck::command_allowed`.

**Generic mode** uses the kernel's `f_hid`. It reads the virtual pad Steam
Input creates for the running "game", so your Deck-side layout applies.

## One-time setup on the Deck

1. **BIOS:** shut the Deck down, hold **Volume Up** and press **Power**,
   choose **Setup Utility**, then go to **Advanced → USB Configuration → USB
   Dual Role Device** and select **DRD**. Save and exit. No software can make
   this change for you.
   - **Windows on the Deck:** if you dual-boot Windows on the Deck, its USB
     ports don't work in DRD mode. Booting from a USB stick may also need
     XHCI.
2. **Sudo password:** if you've never set one, open Konsole in Desktop Mode
   and run `passwd`.
3. **Install:** copy `deckjack` to the Deck, then in Desktop Mode run:
   ```sh
   chmod +x deckjack
   ./deckjack install
   ```
   The installer asks for your password once. It:
   - copies the binary to `/home/.deckjack/bin/deckjack` (root-owned, and
     outside the read-only system partition, so SteamOS updates leave it
     alone);
   - adds a small systemd service, `deckjack-helper.socket`. Games started
     from Game Mode run with Linux's "no new privileges" flag, so they can't
     use `sudo`; the launcher asks this service to switch USB modes instead.
     Only your user can connect to it, and it accepts exactly `up generic`,
     `up clone`, `bind` and `down`. Files in `/etc` survive SteamOS
     updates;
   - adds **DeckJack** and **DeckJack Generic** to your Steam library with
     artwork. If Steam is running, it offers to close and restart it.

To update, copy the new binary over and run `./deckjack install` again. When
upgrading from 0.1, this replaces the old sudo rule with the service. To remove
everything, run `./deckjack uninstall`.

## Using it

1. Launch **DeckJack** in Game Mode.
2. Connect the Deck to the PC with a USB-C cable that carries data.
3. The status screen changes to **CONNECTED** and shows the live inputs,
   including trackpad touches.
4. To quit, hold **View + Menu** for 2 seconds, or use Steam's menu → **Exit
   game**.

**Steam on the Deck is still running.** The Steam and QAM buttons still open
the Deck's menus, and the PC receives those presses too.

**On the PC:** with Steam running, the controller shows up as a Steam Deck
controller under Settings → Controller. Without Steam, Linux's `hid-steam`
driver and SDL games recognise it directly.

## Building

The Deck is x86_64, so any x86_64 Linux machine builds a native binary with
no cross-compiler. Building against musl gives a fully static binary that
doesn't depend on SteamOS's libraries.

```sh
# once
curl https://sh.rustup.rs -sSf | sh     # if you don't have Rust
make setup                               # rustup target add x86_64-unknown-linux-musl

make build      # -> target/x86_64-unknown-linux-musl/release/deckjack (~1 MB, static)
make test
make dist       # -> dist/deckjack-<version>-x86_64.tar.gz

# Optional: push straight to a Deck with SSH enabled
make deploy DECK=deck@steamdeck.local
```

You need a C linker (`cc`, from gcc or clang) on the build machine.

**CI:** `.github/workflows/build.yml` lints, tests and builds on every push.
Pushing a `v*` tag publishes a GitHub release with the tarball.

## Commands

| Command | What it does |
|---|---|
| `deckjack install [--no-steam]` | Install (see above) |
| `deckjack uninstall` | Remove the Steam entries, helper service and binary |
| `deckjack run [--mode clone\|generic] [--headless] [--device /dev/input/eventN]` | The bridge; this is what the Steam entries run |
| `deckjack doctor` | Checks the USB-C controller and its driver, BIOS mode, install, controller interfaces and input devices |
| `deckjack preview out.png [clone\|generic\|problem]` | Renders the status screen to a PNG |

Logs are written to `~/.local/state/deckjack/deckjack.log`. Clone mode logs each
distinct command the PC sends, and whether it was forwarded or blocked.

## Troubleshooting

Run `./deckjack doctor` in Desktop Mode first.

- **"Turn on USB device mode":** the BIOS is still set to XHCI. See setup
  step 1.
- **"Helper service is missing" or "Permission missing":** run
  `./deckjack install` again. This is needed once when upgrading from 0.1.
- **Shows "WAITING FOR PC" forever:**
  - Make sure the cable carries data; many charging cables don't.
  - Plug into a port directly on the PC rather than a hub.
  - Check the log.
- **The PC sees the controller but Steam ignores it:** try **DeckJack
  Generic**. If it works, please share the clone-mode log; the blocked or
  forwarded commands in it show what Steam asked for.
- **Gadget left behind after a crash:** the next launch cleans it up. You can
  also clean up by hand with `sudo /home/.deckjack/bin/deckjack helper down`.

## Limitations

- **Battery:** the PC doesn't charge the Deck in device mode, so the battery
  slowly drains during play.
- **Two Steams, one controller:** both Steam on the Deck and Steam on the PC
  send settings to the controller. deckjack blocks the commands that would
  conflict badly, but Deck-side Steam can still change settings while
  deckjack runs.

  The full chain still needs a real Deck and PC.
- **USB IDs:**
  - Clone mode uses Valve's IDs because the point is to be recognised as
    your Deck's own controller. Use it with your own hardware.
  - Generic mode uses the pid.codes *test* ID `1209:0001`, which is fine
    for personal use.

## Related projects

- [deckjoy](https://github.com/Lucaber/deckjoy) (Go): generic USB gamepad,
  keyboard and mouse, plus Bluetooth.
- [HelloThisIsFlo/Deckpad](https://github.com/hellothisisflo/deckpad):
  wireless, using VirtualHere.
- [Deckypad](https://github.com/thedragonkeeper/Deckypad): network
  controller forwarding.

## License

MIT
