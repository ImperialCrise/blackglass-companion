# Blackglass Companion

The Windows side of [Blackglass](https://github.com/ImperialCrise/blackglass), an app that shows your PC on your Mac.
It sits near the clock, takes care of [Sunshine](https://github.com/LizardByte/Sunshine), the picture engine underneath, and adds what streaming alone cannot do.

<img src="docs/panel.gif" width="460" alt="A Mac asks to connect, the code is typed, the Mac is allowed">

- **One panel** for everything: who is connected, which Macs are allowed, and the code to allow a new one. No need to open Sunshine's page.
- **Shared clipboard:** text and pictures, both ways.
- **Files:** what you send from the Mac lands in a **From Mac** folder on the desktop. Mac screenshots are ready to paste.
- **Files to the Mac:** drop them in the **To Mac** folder on the desktop. They go to the Downloads of the Mac, then move to **Sent**.
- **Music, notifications and finished downloads:** they show up at the notch of the Mac, only while it is connected and only if it asks for them. What notifications say is never written anywhere.
- **PC status:** graphics card, processor and memory, measured only while the page is open on the Mac.
- **Lock:** Windows can lock itself when the Mac leaves.
- **Microphone and camera** of the Mac, used only while a Windows app asks for them.
- **Zero-lag pointer:** the Mac draws the cursor, with the shape Windows wants.
- **Automatic Game mode** when a game fills the screen.
- **No sleep while you are connected.** The PC may sleep again after you leave.

## Install

1. Install Sunshine. The [full guide](https://github.com/ImperialCrise/blackglass/blob/master/docs/install.md) shows how.
2. Download `BlackglassCompanion.zip` from the [releases](https://github.com/ImperialCrise/blackglass-companion/releases) and extract it.
3. Double-click **BlackglassCompanion.exe** and accept. Its panel opens. If Sunshine was already set up, it asks for its user name and password once.
4. For the microphone, also install [VB-CABLE](https://vb-audio.com/Cable/) and choose **CABLE Output** in your Windows apps.

To remove it: Windows **Settings → Apps → Installed apps → Blackglass Companion**.

It needs Windows 10 or 11, 64-bit. The camera needs Windows 11.

## Is it safe?

- It only accepts Macs that you approved with a code. Remove a Mac in the panel and it loses every access.
- Sunshine's user name and password are encrypted by Windows for your account, and only sent to the Sunshine of this PC, recognized by its certificate.
- Connections are encrypted with TLS, on port 48020, and only accepted from private networks, never from the Internet.
- The installer needs administrator rights to create a certificate signed by your own Sunshine, a firewall rule and the virtual camera, and to hide Sunshine's icon (its settings are saved first in `sunshine.conf.before-blackglass`). The program then runs with your normal rights.
- File names from the Mac are cleaned, files stay in their folder, and nothing is ever overwritten.
- Clipboard content that a password manager marks as secret is not sent.
- To recognize a game, it only looks at the window in front and the pointer. It never opens or reads the game itself.

Its log is in `%LOCALAPPDATA%\Blackglass Companion\companion.log`.

## Virtual USB mouse

Some games ignore the mouse that Sunshine creates. The companion can offer a USB mouse to Windows instead, through
[usbip-win2](https://github.com/vadimgrn/usbip-win2), which you install yourself. It is **off by default**: turn it on in
Blackglass, **Settings → Keyboard and mouse**.

This mouse announces itself openly as a Blackglass virtual mouse, and it will stay that way. Anti-cheat systems can see it.
**Do not use it with online games that have anti-cheat:** your account could be banned.

## Build

Install [Rust](https://rustup.rs) with the MSVC tools, then:

```powershell
cargo build --release
```

The program and the camera are in `target\release`. Keep both files together. Run the tests with `cargo test`.

| Folder | Content |
|---|---|
| `companion` | The program: panel, network, clipboard, files, microphone, cursor, game detection, installer |
| `camera` | The virtual camera loaded by Windows |
| `shared` | The memory shared between the two |
| `tools` | The script that films the panel for this page |

## License

[GPL v3](LICENSE).
