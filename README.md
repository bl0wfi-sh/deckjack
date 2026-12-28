# deckjack

Use your Steam Deck as a wired USB controller for another computer.

Launch **DeckJack** from your Steam library in Game Mode, press **A** on
**Start**, and plug the Deck into your PC with a USB-C data cable. Your PC sees the Deck's **own controller**,
just as if it were a Steam Deck controller plugged in over USB: sticks,
trackpads, gyro, all four back buttons and haptics. Steam on the PC
recognises it and gives you full Steam Input. When you quit, the Deck's USB
port goes back to normal.

![Status screen](docs/status-screen.png)

## The menu

DeckJack is one entry in your Steam library. It opens a menu with **Start**
already selected, so **A** starts straight away with your last settings.

![Start menu](docs/menu.png)

| Setting | Choices |
|---|---|
| **Controller** | **Steam Deck (clone)**: the PC sees Valve `28de:1205` "Steam Deck Controller". Default. Steam on the PC handles everything: trackpads, gyro, paddles, rumble.<br>**Generic gamepad**: a plain HID gamepad (`1209:0001`). For a PC without Steam, or a game that wants an ordinary controller. The gamepad comes from your Steam Input layout on the Deck. |
| **Second screen** | **On** adds a **monitor** and a **touchscreen**: the Deck's screen as a second display for an emulator's bottom screen, sim instruments, chat or maps. Linux PCs; see [Second screen](#second-screen-linux-pcs). |
| **USB speed** | **USB 2** (default) or **USB 3**. USB 3 only matters for the second screen, and needs a good USB 3 data cable. |

Use the d-pad or left stick to move, left/right to change a setting, **A** to
select and **B** to quit. Tapping works too. Settings are remembered in
`~/.config/deckjack/settings`. While running, hold **View + Menu** for 2
seconds to come back to the menu.

To skip the menu, put options in the entry's launch options (Steam → entry →
Properties), for example `run --mode generic` or `run --mode clone --screen
--usb3`. Any option starts right away.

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
     Only your user can connect to it, and it accepts exactly `up generic`
     or `up clone` (optionally followed by `screen` and `usb3`), `bind` and
     `down`. Files in `/etc` survive SteamOS updates;
   - adds **DeckJack** to your Steam library with artwork (and removes the
     separate "DeckJack Generic" and "DeckJack Screen" entries of 0.4 and
     earlier). If Steam is running, it offers to close and restart it.

To update, copy the new binary over and run `./deckjack install` again. When
upgrading from 0.1, this replaces the old sudo rule with the service. To remove
everything, run `./deckjack uninstall`.

**Coming from Deckpad?** This project used to be called Deckpad. Remove the
old install first with `/home/.deckpad/bin/deckpad uninstall`, so its service and
Steam entries don't stay behind.

## Using it

1. Launch **DeckJack** in Game Mode and press **A** on **Start**.
2. Connect the Deck to the PC with a USB-C cable that carries data.
3. The status screen changes to **CONNECTED** and shows the live inputs,
   including trackpad touches.
4. Hold **View + Menu** for 2 seconds to go back to the menu, then **B** or
   **Quit** to leave. Steam's menu → **Exit game** also works at any time.

**Steam on the Deck is still running.** The Steam and QAM buttons still open
the Deck's menus, and the PC receives those presses too.

**On the PC:** with Steam running, the controller shows up as a Steam Deck
controller under Settings → Controller. Without Steam, Linux's `hid-steam`
driver and SDL games recognise it directly.

## Second screen (Linux PCs)

**Second screen: On** in the menu turns the Deck's display into a second monitor for the
PC, with touch, over the same cable as the controller. Nothing needs to be
installed on the PC: Linux's built-in **GUD** ("Generic USB Display") driver
drives the screen, and its built-in touchscreen driver handles touch.

**One-time PC setup (clone mode only).** The GUD driver only accepts a few
USB IDs. Generic mode uses one of them, but clone mode has to keep the Steam
Deck controller's ID, so tell the PC's driver to accept that too. Copy
`deckjack` to the PC and run:

```sh
sudo ./deckjack pc-setup          # adds one udev rule; undo with --remove
```

It also checks that the PC's kernel has the `gud` module (most distributions
do; `modinfo gud` to check).

**Using it:**

1. On the Deck, set **Second screen** to **On** in the menu, **Start**, and
   plug in.
2. A monitor called **DeckJack** (1280×800) appears in the PC's display
   settings. Enable it and place it where you like, as with any monitor.
3. Drag a window onto it: an emulator's second screen (Azahar/Citra,
   melonDS, Cemu's GamePad view), a sim's instrument panel, chat, a map.
4. **Touch:** tap the Deck's screen. Once per PC, tell the desktop which
   monitor the touchscreen belongs to:
   - KDE: System Settings → Touchscreen → Target display: DeckJack.
   - GNOME usually matches it by size on its own.
   - X11: `xinput map-to-output <touchscreen> <DeckJack output>`.

The status screen comes back while you hold **View + Menu**, and
whenever the PC turns the monitor off.

**Speed.** GUD sends only the parts of the screen that changed, compressed
with LZ4. That's ideal for chat, wikis, maps and instrument panels.
Full-screen motion is limited by USB bandwidth:

- **USB 2 (default):** roughly 15–25 full-screen updates per second, in
  16-bit colour.
- **USB 3:** set **USB speed** to **USB 3** in the menu. It needs a good USB 3 data cable, and also offers 32-bit
  colour. If the connection drops every so often, the cable can't do USB 3;
  switch back to USB 2.

**How it works.** The gadget gets two more FunctionFS functions after the
controller's interfaces (so Steam on the PC still sees the controller where
it expects): a vendor interface speaking the GUD protocol (mode, EDID,
display on/off, then changed rectangles on a bulk endpoint), and a HID
multi-touch digitizer. The window shows the PC's picture pixel for pixel and
turns taps into touch reports.

**Tested** against the real Linux `gud`, `hid-multitouch` and `hid-steam`
drivers in a VM using the kernel's USB loopback (`dummy_hcd`). It hasn't run
on a Deck yet.

**Diagnostics:** `DECKJACK_SCREEN_DUMP=/tmp/screen.png` saves the last
picture on exit; `DECKJACK_TOUCH_TEST=1` taps the middle of the screen every
two seconds.

**Windows** has no GUD driver; a Windows PC app is planned.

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
| `deckjack uninstall` | Remove the Steam entry, helper service and binary |
| `deckjack run [--mode clone\|generic] [--screen] [--usb3] [--headless] [--device /dev/input/eventN]` | What the Steam entry runs. Without options it shows the menu; with any, it starts right away |
| `deckjack doctor` | Checks the USB-C controller and its driver, BIOS mode, install, controller interfaces and input devices |
| `deckjack preview out.png [clone\|generic\|screen\|problem\|menu]` | Renders the status screen to a PNG |
| `sudo deckjack pc-setup [--remove]` | On a Linux PC: let its display driver use the Deck's screen in clone mode |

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
- **The PC sees the controller but Steam ignores it:** try **Generic
  gamepad** in the menu. If it works, please share the clone-mode log; the blocked or
  forwarded commands in it show what Steam asked for.
- **Second screen: no DeckJack monitor on the PC:**
  - Clone mode: run `sudo ./deckjack pc-setup` on the PC once, then replug.
  - Check `dmesg` on the PC for `gud` lines, and the status line on the Deck.
- **Second screen: taps land on the wrong monitor:** map the touchscreen to
  the DeckJack monitor (see [Second screen](#second-screen-linux-pcs)).
- **Disconnects every minute or so:** usually the cable. Try a short USB-C
  data cable, and use USB 2 in the menu.
- **Gadget left behind after a crash:** the next launch cleans it up. You can
  also clean up by hand with `sudo /home/.deckjack/bin/deckjack helper down`.

## Limitations

- **Battery:** whether the Deck charges depends on the PC's port. The second
  screen uses more power.
- **Two Steams, one controller:** both Steam on the Deck and Steam on the PC
  send settings to the controller. deckjack blocks the commands that would
  conflict badly, but Deck-side Steam can still change settings while
  deckjack runs.
- **Testing:** both controller modes work on a real Deck and Linux PC. The
  second screen is tested against the real kernel drivers in a VM, not yet on
  a Deck.
- **USB IDs:**
  - Clone mode uses Valve's IDs because the point is to be recognised as
    your Deck's own controller. Use it with your own hardware.
  - Generic mode uses the pid.codes *test* ID `1209:0001`, which is fine
    for personal use. With the screen it uses `1209:4fb3`, the pid.codes ID
    set aside for GUD displays, because that's what the PC's driver binds to.

## Related projects

- [deckjoy](https://github.com/Lucaber/deckjoy) (Go): generic USB gamepad,
  keyboard and mouse, plus Bluetooth.
- [HelloThisIsFlo/Deckpad](https://github.com/hellothisisflo/deckpad):
  wireless, using VirtualHere.
- [Deckypad](https://github.com/thedragonkeeper/Deckypad): network
  controller forwarding.

## License

MIT
