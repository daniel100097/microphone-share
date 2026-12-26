<img src="assets/logo.svg" width="64" height="64" alt="Microphone Share logo">

# Microphone Share

A Linux GPUI app that connects two computers and makes each computer’s microphone available on the other as **Shared Microphone**. It can also send stereo system audio from one computer to the other computer’s speakers. It works with PulseAudio and PipeWire’s PulseAudio service (`pipewire-pulse`).

## Run on both computers

On an x86-64 Linux desktop, install the app for your user with Python 3.8 or newer. The installer downloads the latest stable binary and adds Microphone Share to the applications menu and your configured Desktop folder. [Download the desktop installer](https://github.com/daniel100097/microphone-share/releases/latest/download/install.py)

```sh
curl -fL https://github.com/daniel100097/microphone-share/releases/latest/download/install.py -o install.py
python3 install.py
```

Open **Microphone Share** from the shortcut. Each launch can check for updates in the background, at most once a day. The installer verifies the archive’s SHA-256 digest and tests the replacement executable. The updated binary takes effect on a subsequent launch. You can run the installer again to update immediately.

On desktops with a StatusNotifierItem/AppIndicator tray, closing the window keeps the app running and preserves active audio connections. Click the tray icon, choose **Open Microphone Share**, or launch the desktop shortcut again to restore the window. An incoming pairing request also opens the window. Choose **Quit** from the tray menu to disconnect and exit. On desktops without a supported tray, closing the window exits the app.

The binary is built on Ubuntu 24.04 and uses an X11 or Wayland desktop with a Vulkan-capable driver and a running per-user audio server. On Ubuntu or Debian, install these runtime dependencies if needed.

```sh
sudo apt install fonts-dejavu-core pulseaudio-utils libxcb1 libxkbcommon0 libxkbcommon-x11-0
```

For a portable install, extract the archive and run `./microphone-share`. [Download the Linux archive](https://github.com/daniel100097/microphone-share/releases/latest/download/microphone-share-linux-x86_64.tar.gz)

To build from source on Ubuntu or Debian, use a current stable Rust toolchain and install the development packages.

```sh
sudo apt install build-essential pkg-config libfontconfig-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libwayland-dev fonts-dejavu-core pulseaudio-utils
cargo run --locked
```

You can install the executable with `cargo install --locked --path .` and launch it with `microphone-share`. To listen on a different TCP port, run `microphone-share --port 50000`.

## Connect

1. On either computer, choose **Connect** beside the other computer in **Nearby devices**. LAN discovery uses mDNS on UDP port 5353. You can also use **Direct connection** with a hostname, IPv4 address, or IPv6 address. Examples include `studio.local`, `192.168.1.25:50000`, and `[2001:db8::25]:50000`.
2. On the other computer, choose **Accept connection** to start the key exchange.
3. Compare all five groups of the pairing code in person or over a trusted call. The microphone switch starts off for each connection. Turn on **Share this computer’s microphone** only on a PC whose microphone you want to send. Choose **Codes match** on both machines if the codes match. Choose **Decline** if they differ.
4. In your recording, meeting, or streaming app, select **Shared Microphone**. Disconnect from either computer to stop sharing and remove the virtual inputs.

After both people confirm, the app remembers the device under **Saved devices**. Choose **Reconnect** to send a new request or **Forget** to remove the entry. Names and reconnect addresses are stored in `$XDG_CONFIG_HOME/microphone-share/connections.json`, normally `~/.config/microphone-share/connections.json`. Every session gets fresh keys, requires acceptance, and starts with audio sharing off. An incoming peer must advertise a listening port for its address to be saved. Reconnecting across the internet still requires a reachable address and port.

When local sharing is enabled, the app captures the default recording source when the session opens, excluding monitor sources and its own virtual input. If the default is excluded, it uses the next available input. A computer without a local input can still receive audio. Select your preferred local microphone in the system sound settings before pairing.

### Play system audio on the other computer

1. On the receiving PC, select the speakers or headphones you want to use in Linux sound settings.
2. Connect the two apps. On the pairing screen, set **System audio** to **Send** on the source PC and **Play** on the receiving PC. Confirm the matching codes on both machines. Leave the microphone switch off for system audio alone.
3. On the source PC, select **Remote Speakers** as the system output to send desktop sound. To send a single app, select **Remote Speakers** for that app in its output settings or the system mixer. The receiving PC plays the stream through its selected output.

System audio defaults to **Off** for each connection. Disconnect to remove the virtual output. Both PCs need a version with system audio support. An older microphone-only app can still initiate a microphone session with an updated receiver.

### Across the internet

Enter the other computer’s reachable public IP address, DNS name, or VPN address. The default is **TCP 47321**. Allow inbound connections to that port on the accepting computer. Behind a typical IPv4 NAT, forward the port from its router to that computer. If neither side has a publicly reachable port, use a VPN that provides connectivity between the peers. The address shown under **This computer** is a local-network address.

### Audio and encryption

Each connection uses a fresh Noise XX handshake (`Noise_XX_25519_ChaChaPoly_BLAKE2s`). The displayed code comes from the handshake transcript and authenticates the connection when compared independently. Microphone capture and virtual input creation start after both confirmations. One active peer can connect at a time.

Audio travels directly over TCP as 48 kHz signed 16-bit PCM. The mono microphone stream uses about 0.8 Mbit/s in each direction. Enabling stereo system audio adds about 1.5 Mbit/s from sender to receiver. The virtual input uses `module-null-sink` and `module-remap-source`. To check the active input from a terminal, run `pactl list short sources` and look for `micshare_remote`.

## Publish a release

GitHub Actions runs the Rust tests, builds the release executable, and checks that it starts with `--help` on every branch push and pull request. The Linux archive and desktop installer are available under **Artifacts** on the workflow run.

To publish the tested archive to **Releases**, push a new version tag on the commit you want to ship. For example, these commands publish version 0.1.2 from the current commit.

```sh
git tag v0.1.2
git push origin v0.1.2
```
