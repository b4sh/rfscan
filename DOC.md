# rfscan: documentation

The full description of rfscan's functions. A short introduction and the quick start are in [README.md](README.md); `rfscan -h` lists the most used options, `rfscan --help` all of them.

rfscan is meant to run as your own small server: on a Raspberry Pi or a PC next to the antenna, listened to and controlled in a browser on a PC or a phone. See [Running rfscan as a server](#running-rfscan-as-a-server). Local audio and the text interface (TUI) are available on the computer it runs on.

- [Installation](#installation)
- [Receiver setup](#receiver-setup)
- [Running rfscan as a server](#running-rfscan-as-a-server)
- [Web GUI](#web-gui)
- [Scanning](#scanning)
- [Detection and stopping](#detection-and-stopping)
- [Channel file: names and modes](#channel-file-names-and-modes)
- [Exclusions](#exclusions)
- [Activity log](#activity-log)
- [Airband channel numbers (8.33 kHz)](#airband-channel-numbers-833-khz)
- [Audio](#audio)
- [Digital voice through DSD-FME](#digital-voice-through-dsd-fme)
- [Audio recording](#audio-recording)
- [Console mode and log file](#console-mode-and-log-file)
- [TUI](#tui)
- [IQ recording](#iq-recording)
- [Configuration file](#configuration-file)
- [Files](#files)

## Installation

rfscan needs SoapySDR with the module (driver) of your receiver.

**Windows, ready package.** Download the zip from the Releases page of the repository and unpack it anywhere. It contains `rfscan.exe` with SoapySDR, the receiver drivers and their libraries, so PothosSDR is not needed (an installed PothosSDR does not get in the way). Install the WinUSB driver for your receiver with [Zadig](https://zadig.akeo.ie/), e.g. for an RTL-SDR. An Airspy needs no driver installation (Windows sets up its driver by itself), an SDRplay needs the SDRplay API service instead. For an SDRplay, copy `extras\sdrplay\sdrPlaySupport.dll` of the package to `lib\SoapySDR\modules0.8\` and the `sdrplay_api.dll` (x64) of your SDRplay API installation next to `rfscan.exe` (the module is kept aside because without that library SoapySDR would report a failed module at every start).

**Windows, building from source.** Install [PothosSDR](https://downloads.myriadrf.org/builds/PothosSDR/) and add it to `PATH` (the installer offers it). The USB driver is installed as for the ready package (above). Build rfscan with [Rust](https://rustup.rs/): `cargo build --release`.

- **RTL-SDR with PothosSDR:** the last PothosSDR (2021) has an old `rtlsdr.dll`, with which rfscan crashes when it closes an RTL-SDR (exit code 139; the scan itself works and everything is saved before). Replace `C:\Program Files\PothosSDR\bin\rtlsdr.dll` with the x64 `rtlsdr.dll` from a current [rtl-sdr-blog](https://github.com/rtlsdrblog/rtl-sdr-blog/releases) release (keep a copy of the old one), or put it next to `rfscan.exe`, which affects rfscan only.
- **SDRplay with PothosSDR:** PothosSDR has the SDRplay API library 3.07 (`sdrplay_api.dll` from 2020), which does not work with a current SDRplay API service (no device found, the RSP is reset). Put the `sdrplay_api.dll` (x64) of your installed SDRplay API next to `rfscan.exe`; the module then warns that the version differs from its build version, but works (checked with API 3.15).

**Linux, Debian packages.** Every release from 0.8.0 on has Debian packages for 64-bit ARM (`rfscan_X.Y.Z-1_arm64.deb`, e.g. a Raspberry Pi with a 64-bit system) and x86 (`rfscan_X.Y.Z-1_amd64.deb`), each with a `.sha256` file. They are built in Debian 12 and run on Debian 12 and 13, Raspberry Pi OS bookworm and trixie, Ubuntu 24.04 and newer; Ubuntu 22.04 and older, 32-bit systems and other distributions build from source (below). The one-line install uses them by itself. By hand, install the package together with the module of your receiver, without the recommended packages (`libsoapysdr0.8` recommends every SoapySDR module):

```
sudo apt install --no-install-recommends ./rfscan_X.Y.Z-1_arm64.deb soapysdr-module-rtlsdr
```

The package installs `/usr/bin/rfscan`, the documentation in `/usr/share/doc/rfscan` and the systemd service `/usr/lib/systemd/system/rfscan@.service`. The service is **not enabled** after the installation: rfscan starts at boot only after `sudo systemctl enable --now rfscan@USER`, with the name of the user it should run as (see [As a service](#as-a-service-linux-raspberry-pi)); the package prints this command when it is installed. An upgrade restarts the running services with the new version. To remove the package: `sudo apt remove rfscan`, which also stops and disables its services. (The 0.8.0 package has no `rfscan@.service`; a service installed with it by the one-line install is `/etc/systemd/system/rfscan.service`, see [As a service](#as-a-service-linux-raspberry-pi) for the change to the new one.) Your files in `~/.config/rfscan` stay. An installation from source (`/usr/local`) and the package should not be installed together, because both put `rfscan` on `PATH`: the one-line install removes the other one when it switches (below); by hand, remove the source installation first with `/usr/local/src/rfscan/packaging/linux/install.sh --uninstall` (or `install.sh --uninstall` in your clone), or the package with `sudo apt remove rfscan`.

**Linux, one-line install** (Debian, Ubuntu, Raspberry Pi OS: systems with `apt`). Run as a normal user, not with `sudo`:

```
curl -fsSL https://rfscan.sq1kw.info/get.sh | sh
```

First the script lists the SoapySDR modules (receiver drivers) your system offers in `apt`, marks the installed ones and asks which to install: numbers separated by spaces, `none`, or Enter for RTL-SDR only. Modules you do not choose are not removed; to add one later, run the command again or `sudo apt install --no-install-recommends soapysdr-module-NAME` (without that option apt also installs every other module). **Do not choose `mirisdr` for an SDRplay receiver.** It is meant for cheap SDRplay RSP1 clones with the Mirics MSi2500/MSi001 chips, which the original SDRplay receivers also have, so it takes an SDRplay RSP without the SDRplay API: rfscan then opens the receiver through it, loses samples (the console fills with `O`) and hangs, and the receiver may need to be unplugged (or the computer restarted) before the SDRplay API can use it again. With an SDRplay, choose `sdrplay`; if `mirisdr` is installed, remove it: `sudo apt remove soapysdr0.8-module-mirisdr`. The last item, SDRplay, is not in `apt`: it can be chosen once the SDRplay API is installed (see SDRplay on Linux below), and the script then builds the module from [SoapySDRPlay3](https://github.com/pothosware/SoapySDRPlay3), kept in `/usr/local/src/SoapySDRPlay3` like the rfscan sources (also with `cmake` from `apt`), and installs it to `/usr/local/lib/SoapySDR/modules0.8`; an installed SDRplay module is not built again (to rebuild it, remove it first and run the command again); to remove it: `sudo rm /usr/local/lib/SoapySDR/modules0.8/libsdrPlaySupport.so` and `sudo rm -rf /usr/local/src/SoapySDRPlay3`. Before it changes anything, the script prints what it will do and waits for `y`: the missing build packages and modules (installed with `sudo apt-get install`), Rust through rustup into `~/.cargo` when `cargo` is not there (rustup adds `~/.cargo/bin` to `PATH` in your shell profile), and the version: it asks first whether to install the latest release (the default) or the development version (`main`, the newest changes, may be unfinished); `... | sh -s -- --main` selects the development version without asking. **The package path.** For the latest release on `arm64` or `amd64` with the C library of Debian 12 or newer (glibc 2.36), when the release has a package, the script needs no build packages, no Rust and no clone: the summary shows the package and its size and the system packages apt installs with it; after the confirmation it downloads the package to a temporary directory, checks its SHA-256 and installs it with `apt` together with the chosen modules (on a Raspberry Pi 4 well under a minute plus the download). The same version already installed is not installed again, so running the command again only adds modules or the service. An installation from source is removed after the package is installed: `/usr/local/bin/rfscan`, `/usr/local/share/doc/rfscan` and `/usr/local/src/rfscan` (listed in the summary), and the service unit of the source installation (`/etc/systemd/system/rfscan@.service`), so the one of the package is used; a `systemctl edit` override that runs `/usr/local/bin/rfscan` is changed to run `/usr/bin/rfscan`. The SDRplay module is still built from source, with `cmake` and the build packages it needs. **The source path** is used for the development version, another architecture (e.g. a 32-bit Raspberry Pi OS), an older system and a release without packages; the summary says why. An installed package is removed (`sudo apt-get remove rfscan`) once rfscan has been built from source, and an enabled service gets its own unit, `/etc/systemd/system/rfscan@.service`, which runs `/usr/local/bin/rfscan` (changed in the overrides too). The sources go to `/usr/local/src/rfscan`, a git clone owned by you (created with `sudo`); every run brings them to the chosen version and discards local changes there. It then builds and installs rfscan with `packaging/linux/install.sh` (below) and removes the build files (`cargo clean`, about 380 MB), so every run is a full build, about 7.5 minutes on a Raspberry Pi 4. At the end it asks whether to enable the systemd service `rfscan@USER` for you (see [Running rfscan as a server](#running-rfscan-as-a-server)); without a `y` it stays off. Later, without a new build: `/usr/local/src/rfscan/packaging/linux/install.sh --no-build --service` (after a source installation) or `sudo systemctl enable --now rfscan@USER` (after a package installation). On an update an enabled service is restarted with the new version, and an installed but disabled one is left as it is. **To update**, run the same command again. **To uninstall** a source installation: `/usr/local/src/rfscan/packaging/linux/install.sh --uninstall` (the program, the documentation and the service), then `sudo rm -rf /usr/local/src/rfscan`; a package: as above. Your files in `~/.config/rfscan` stay. The SDRplay API and DSD-FME are installed separately (below).

**Linux, including the Raspberry Pi, step by step.** Tested on a Raspberry Pi 4 (4 GB) with Debian 13 (64-bit). Install SoapySDR with its development files, the modules of your receivers and the build tools from the system packages, then [Rust](https://rustup.rs/), and build and install rfscan (as a normal user, not with `sudo`):

```
sudo apt install build-essential pkg-config clang libclang-dev git libsoapysdr-dev soapysdr-module-rtlsdr soapysdr-module-airspy libasound2-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
git clone https://github.com/b4sh/rfscan
cd rfscan
packaging/linux/install.sh
```

The script checks the build dependencies (when one is missing it prints the `apt` command and stops; it installs no system packages itself), builds rfscan with `cargo build --release` and asks for `sudo` only to copy the program to `/usr/local/bin/rfscan` and the documentation to `/usr/local/share/doc/rfscan`. Another location: `PREFIX=/opt/rfscan packaging/linux/install.sh`. `--no-build` installs an already built `target/release/rfscan` (with `--service` and no build, it installs only the service for the installed program), `--uninstall` removes the installed files and the service (your files in `~/.config/rfscan` stay). To update: `git pull` and run the script again. Without installing, the program is `target/release/rfscan` after `cargo build --release`. The build takes about 7 minutes on a Raspberry Pi 4. The Airspy and RTL-SDR packages set up the USB access by themselves (udev rules), so the receivers work without root. An RTL-SDR is also taken by the kernel's DVB-T driver; librtlsdr detaches it when rfscan opens the receiver and attaches it again on exit, but after a few runs the stream may stop (`the stream delivers no samples`). Block the DVB-T driver once (the Debian packages do not do it, and `install.sh` prints these commands when it is not blocked): unplug the receiver, run

```
printf 'blacklist dvb_usb_rtl28xxu\nblacklist rtl2832_sdr\nblacklist rtl2832\n' | sudo tee /etc/modprobe.d/blacklist-rtlsdr.conf
sudo modprobe -r dvb_usb_rtl28xxu rtl2832_sdr rtl2832
```

and plug it in again.

**SDRplay on Linux.** The SDRplay API is not in the system packages. Install the API for Linux from [sdrplay.com/api](https://www.sdrplay.com/api/) (the installer `SDRplay_RSP_API-Linux-*.run` also covers the 64-bit Raspberry Pi; it asks you to accept the SDRplay license and installs the `sdrplay` service), then build the SoapySDR module (the one-line install above does this when you choose SDRplay):

```
git clone https://github.com/pothosware/SoapySDRPlay3
cd SoapySDRPlay3 && cmake -S . -B build && cmake --build build -j4 && sudo cmake --install build && sudo ldconfig
```

It is installed to `/usr/local/lib/SoapySDR/modules0.8`, where SoapySDR finds it (`rfscan --list-devices` shows `sdrplay OK` among the loaded modules).

On Linux `--list-devices` lists every ALSA device of a sound card (`hw:`, `plughw:`, `dmix:` ...), with its ALSA name in brackets, e.g. `--audio-device "plughw:CARD=Headphones"`. A Raspberry Pi without speakers runs with `--local-audio off` and plays the audio in the [web GUI](#web-gui).

`rfscan --list-devices` shows the receivers SoapySDR sees, with their frequency ranges, sample rates, gain stages, sample format, driver settings and stream arguments, plus the SoapySDR version and module diagnostics (useful when no receiver is found). Sound cards (SoapySDR `driver=audio`) are listed but never used as receivers. `--device` chooses a receiver in Soapy syntax, e.g. `--device driver=rtlsdr` or `--device driver=airspy,serial=...`; without it rfscan takes the first free one.

Next: [set up the receiver](#receiver-setup), then [run rfscan as a server](#running-rfscan-as-a-server).

## Receiver setup

Good results depend first of all on a few settings of your receiver, and rfscan cannot guess them:

- **Sample rate (`--sample-rate`).** Without it rfscan takes the highest rate the device reports, which is not always the best one. A rate the receiver or the USB link cannot sustain loses samples (overflows: the driver prints `O` in the console, rfscan counts them in the statistics and warns in the console and the log when they keep coming) and gives false or missed detections. Example: an RTL-SDR reports up to 3.2 MSps, but runs stably at `--sample-rate 2.4M`; at a higher rate, especially with a too short `--settle`, it can stop responding, and rfscan then ends with `setFrequency ... failed` or `the stream delivers no samples`. Unplug the receiver and plug it in again: it may stay stuck until then. Choose the highest rate that runs without overflows.
- **Gain (`--gain`).** The receiver's automatic gain is often a poor choice for scanning (on an RTL-SDR it is very bad). Too little gain hides weak signals, too much overloads the receiver with intermod and false signals. Find good values for your antenna and location, e.g. in SDR# or another SDR program, and give them as gain stages (`rfscan --list-devices` lists the stages of your receiver), e.g. `--gain "LNA=9,MIX=10,VGA=7"` on an Airspy or `--gain "TUNER=30"` on an RTL-SDR.
- **Settle time (`--settle`).** After a retune the receiver still delivers samples of the previous frequency for a while; scanning them shows "ghosts" of signals in wrong places. The default 20 ms fits an Airspy, but not every receiver. `rfscan --calibrate` measures it (see below).
- **Stream buffers (`--stream-args`).** Some drivers deliver samples in large blocks, so after a retune a whole block still comes from the previous frequency and the settle gets long. Smaller buffers shorten it. The arguments differ between drivers: `rfscan --list-devices` lists them for your receiver (e.g. `bufflen` and `buffers` on an RTL-SDR). A sign of large buffers: a long settle from `--calibrate`, and a `--bench` warning that the read is shorter than the duration of the samples.

`--gain` holds the whole receiver configuration in Soapy syntax `key=value,...`, applied in the order given: gain stages (`LNA=9`), driver settings (`bitpack=true`), and `agc=true|false`, `antenna=NAME`, `bandwidth=Hz`, `dcoffset=true|false` (below). Setting a gain stage switches the hardware AGC off, unless the same option says `agc=true` (e.g. `agc=true,VGA=7` on an Airspy: AGC controls LNA and mixer, VGA is manual). Without `--gain` rfscan changes no driver settings. rfscan never switches on a bias tee (antenna power) by itself; if your antenna needs it, give it explicitly, e.g. `--gain "biastee=true"` on an Airspy.

Settings found so far (other receivers welcome):

| Receiver | Settings | `--settle` |
|---|---|---|
| Airspy Mini | `--gain "agc=true,VGA=7"` (stream arguments not needed) | 20 ms |
| RTL-SDR (R828D, rtl-sdr-blog driver) | `--sample-rate 2.4M --gain "TUNER=28" --stream-args "bufflen=16384,buffers=64"` | 63 ms (113-125 ms with the default stream buffers) |
| RTL-SDR (R828D) on a Raspberry Pi 4 (Debian librtlsdr 2.0) | the same | 63 ms (`--calibrate` on a carrier with an SNR of 33 dB suggests 23 ms, 88 ms with the default stream buffers; in a band with very strong signals ghosts stayed up to about 45 ms, while in a quiet band 30 ms worked) |
| SDRplay RSP1A (API 3.15) | `--sample-rate 6M --gain "IFGR=43,RFGR=4"` (no stream arguments; above 6 MSps occasional overflows; `IFGR` is an attenuation, a higher value means less gain; the hardware AGC, `agc=true`, changes the gain while scanning, so the noise level jumps and the whole mini-spectrum rises for a while) | 63 ms (measured at 8 MSps) |
| SDRplay RSP1A on a Raspberry Pi 4 (API 3.15.2, SoapySDRPlay3 0.5.2) | the same | 63 ms (`--calibrate` suggests 38 ms, but in a band with very strong signals ghosts stayed at 38 ms; clean from about 50 ms) |

**SDRplay: DC removal off to save CPU (`dcoffset=false`).** The SDRplay API service (`sdrplay_apiService`) removes the DC component (the spike at the tuned frequency) and corrects the IQ balance of every sample itself, and this takes much of its CPU time. With a fixed gain (AGC off) rfscan does not need it: it skips the channels next to the tuned frequency anyway (`--dc-guard`, `--dc-mask`) and rejects signals that move with the tuning (`--confirm`). `dcoffset=false` in `--gain` switches both off in the SDRplay API, e.g. `gain = "IFGR=43,RFGR=4,dcoffset=false"` in `rfscan.conf`. Measured on a Raspberry Pi 4 with an RSP1A at 6 MSps: the service used about 38% of one CPU core with the correction and about 19% without it (at 10 MSps about 35% and 21%), with no difference in the scanning. It is applied after the other keys, and only with AGC off: with `agc=true` rfscan refuses it at startup, because the AGC would count the DC component as signal and lower the gain (by 12-20 dB in the measurement). Switching AGC off does not switch the DC removal off by itself: without `dcoffset` the driver default (on) stays. The startup summary shows the state (`DC removal on|off`). The key uses the generic SoapySDR DC offset mode, so it works with any driver that has one (`rfscan --list-devices`: `automatic DC correction: yes`); a driver without it gives an error.

The gain depends on your antenna and location; the stream arguments and the settle depend on the receiver. All of these can be kept in the [configuration file](#configuration-file), one file per receiver if you have several.

A receiver without a TCXO may need a frequency correction: `--ppm 1.5` (the same value as in SDR# or SDR++). It is done by the SoapySDR driver; `rfscan --list-devices` shows whether the driver supports it (`frequency correction (ppm): yes`), otherwise `--ppm` gives an error.

### Calibrating `--settle`

```
rfscan --calibrate --scan-range 144M-146M
```

with your other settings (sample rate, gain, stream arguments) on the command line or in the configuration file. The calibration needs a strong constant signal (SNR of at least 20 dB) in the given range: a beacon, a repeater with a carrier, or, with the antenna disconnected, a carrier of the receiver itself (most receivers have a few; SDR# shows them). It alternately tunes to the window with the signal and to a window one sample rate away, and checks after how many milliseconds the signal no longer shows up in the second one. It measures for up to about 4 minutes (`--duration` shortens it), prints a line per settle value tried, suggests a value with a margin and asks whether to save it to the configuration file (`--config FILE` or the default one; other lines of the file stay unchanged). When the settle is long and the driver has stream arguments, it also points to them.

### Benchmark

`rfscan --bench --scan-range ...` retunes through the scan plan without detection and reports the retune time, windows per second, MHz per second and overflows (10 s, or `--duration`). Useful for comparing sample rates and stream arguments.

## Running rfscan as a server

The usual way to run rfscan: on a computer next to the antenna (a Raspberry Pi or any PC, without a monitor or a sound card), scanning all the time, while you watch, hear and control it in a browser on a PC or a phone, in the home network or over a VPN. Several browsers can be connected at once.

Out of the box rfscan serves its web page to its own computer only and plays the audio on its sound card. Two settings make it a server. Put them in the [configuration file](#configuration-file), together with those of your [receiver](#receiver-setup):

```
# ~/.config/rfscan/rfscan.conf
scan-range = ["144M-146M", "430M-440M:12.5k"]
gain = "agc=true,VGA=7"      # the values for your receiver
settle = 20
web-gui = "0.0.0.0:7373"     # the web page for the home network
local-audio = "off"          # the sound only in the browsers
```

Then start `rfscan`. It prints the link with the address of the computer and the access token:

```
web GUI: http://192.168.1.20:7373/?t=TOKEN
```

Open the link on the phone or the PC, bookmark it (the token stays the same after a restart) and tap **Audio**. For sound with the phone locked turn on **Background**. The [web GUI](#web-gui) section describes the page.

- `local-audio = "off"` is needed on a computer without a sound card, where rfscan otherwise stops at startup with an error.
- The page has no encryption and is meant for a home network or a VPN only: do not forward its port on the router. See [Security](#web-gui).
- On Windows rfscan runs as a server in its console window (there is no service) and Windows may ask to allow it through the firewall.

### As a service (Linux, Raspberry Pi)

The service is `rfscan@USER`: rfscan runs as the user named after the `@`. It is off until you enable it. The Debian package brings the service file; enable it for your user with

```
sudo systemctl enable --now rfscan@USER
```

The one-line install asks at the end whether to do this for you, and after a build from source `packaging/linux/install.sh --service` installs the service file (`/etc/systemd/system/rfscan@.service`) and enables the service for the user who ran it. The service starts at boot, is started again after an error (e.g. a receiver not plugged in yet) and needs no `screen` or open SSH session. It is started with `--console-level warn` (only errors, warnings and the web GUI link go to the system log, which spares the SD card), and every other setting comes from that user's `~/.config/rfscan/rfscan.conf` (the example above). The detected transmissions then go only to a log file of their own, if you want one: `log = "/home/USER/rfscan.log"`.

```
journalctl -u rfscan@USER -f              # the log, with the web GUI link at the start
sudo systemctl restart rfscan@USER        # after changing rfscan.conf
sudo systemctl stop rfscan@USER           # stops cleanly: the activity log is saved, the receiver released
sudo systemctl disable --now rfscan@USER  # stop it and do not start it at boot
```

Another console level for the service (the command line of the service wins over `rfscan.conf`): `sudo systemctl edit rfscan@USER`, add

```
[Service]
ExecStart=
ExecStart=/usr/local/bin/rfscan --console-level info
```

(`/usr/bin/rfscan` when rfscan comes from the Debian package) and restart the service. `install.sh --uninstall` and `sudo apt remove rfscan` stop and disable the service and remove it together with the program. To run it as another user: `sudo systemctl disable --now rfscan@OLD`, then `sudo systemctl enable --now rfscan@NEW`.

**The older service `rfscan`** (`/etc/systemd/system/rfscan.service`, version 0.8.0 and older) is replaced by the one-line install and by `install.sh --service`: `rfscan@USER` gets its user and its `systemctl edit` overrides and is enabled only when the old one was. After installing the package by hand, remove the old service yourself before enabling the new one: `sudo systemctl disable --now rfscan` and `sudo rm /etc/systemd/system/rfscan.service`.

### On one computer: local audio and the TUI

rfscan also works as an ordinary program on the computer you sit at. With the default settings it plays the audio on the sound card (`--audio-device` chooses another output, see [Audio](#audio)) and the web page is at the link printed at startup, `http://127.0.0.1:7373/?t=TOKEN`. `--tui` replaces the console log with the [text interface](#tui), where keys control the scanner; the web page keeps running next to it. The two can be combined: with the local audio on and the page open to the home network, **Mute PC** on the page mutes the computer.

## Web GUI

The web page is the main way of using rfscan: watching, hearing and controlling the scanner from a phone or a desktop browser, wherever the receiver is. rfscan always starts it. By default it listens on this computer only, `127.0.0.1:7373`; open the link with the token printed at startup (see Security below). `--web-gui [HOST:]PORT` changes the address and `--web-gui off` turns it off:

```
rfscan --scan-range 144M-146M                          # this computer only: 127.0.0.1:7373
rfscan --scan-range 144M-146M --web-gui 0.0.0.0:7373   # the home network
rfscan --scan-range 144M-146M --web-gui off            # no web page
```

When the port is taken (e.g. by another rfscan), rfscan stops with an error; choose another port or `--web-gui off`.

rfscan prints the link at startup. The **Scanner** tab shows the frequency or channel number with its name, the state, the signal level, while scanning the spectrum of the current window and its tuner frequency, and has buttons for pause, skip, exclude (with a note, for good or for 10 / 30 / 60 minutes), undo, squelch, noise reduction and audio. The other tabs:

- **History** and **Activity:** tapping an entry names the channel, sets the `digi` mode, switches its audio recording, deletes or excludes it. **Exclude** opens the same sheet as on the **Scanner** tab, and **Cancel** there goes back to the channel. **Delete** deletes a saved channel from the channel file and, with **Also delete from Activity**, its activity log entry; for a channel that is not saved it deletes only the activity log entry. The activity log is sorted by tapping a column header.
- **Exclusions:** tapping one edits its note, keeps a timed one for good or deletes it; a timed one shows the minutes left.
- **Recordings** (with `--record-dir`): play or delete.

Above the list tabs (on a phone: above the bottom bar) a large button opens the **scan list**: **Ranges** in range mode, **Channels** in channel mode, with the number switched on out of all, e.g. `Ranges 3/5`. See [Scan list](#scan-list-switching-ranges-and-channels).

The page has a dark and a light theme. It works with the console mode and with `--tui`, and several browsers can be connected at once, each with full control.

The audio is sent to the browser as 8 kHz μ-law (64 kbit/s, 300-3000 Hz) after **Audio** is tapped (browsers need a tap before playing sound); the delay is about 0.2-0.3 s more than the local audio. With `--local-audio off`, the usual setting of a server, the page is the only audio, so it turns its audio on by itself; when the browser still waits for a tap, the button shows **Tap to start audio** and the first tap anywhere on the page starts the sound. An ordinary browser tab usually needs this tap, because browsers block sound until a page has been touched. A page installed as an app (PWA) started without a tap in Chrome on a phone and on a PC. With the local audio on (the default) the computer keeps playing next to the browsers, and **Mute PC** mutes it (like `m` in the TUI).

**Minimized or locked.** The audio has two modes, chosen with the **Background** button. Every time the page opens, Background is off. By default **Audio** has the lowest delay and keeps playing with the page minimized on a PC, but a locked phone stops it. With **Background** on, the audio comes as an HTTP stream at `/stream.wav` (uncompressed, 128 kbit/s instead of 64 kbit/s, with the same token), also while the page is open: Chrome on Android keeps playing with the screen locked, also over plain HTTP. It starts after about 4 s of silence and stays about 3 s behind. The browser shows its own media controls with the rfscan icon: pause stops the sound of this browser, and play restarts the stream, again after about 4 s. The scanner keeps scanning and other browsers are not affected. After a pause the **Audio** button shows **Audio paused**, and tapping it also restarts the sound. Firefox on Android loses the connection soon after locking, so there is no sound while locked; the page reconnects by itself after unlocking. Safari on macOS and every browser on iOS (they all use the Safari engine) play both modes; the page asks iOS to play **Audio** also with the silent switch on. A page with the audio off is left to sleep, which saves the battery. A battery saver of the phone can still close the browser.

**Security.** The web GUI is meant for a home network or a VPN only. It uses plain HTTP (no HTTPS, no encryption) and has no advanced security: do not expose it to the internet (no port forwarding on the router). The page needs a token in the link (`http://IP:PORT/?t=TOKEN`) on every address, `127.0.0.1` too: a random one created at the first start and kept in `~/.config/rfscan/web-token` (so a bookmark on the phone keeps working after a restart; delete the file for a new token), or a fixed one from `--web-token TOKEN` (e.g. in `rfscan.conf`), which takes precedence. The token also keeps other web pages open in the same browser from controlling rfscan. Without it the page shows only a refusal. Windows may ask to allow rfscan through the firewall the first time it listens on the network.

**Home screen.** Added to the home screen of a phone, the page opens as an app without the address bar: on iOS also over plain HTTP, on Android only over HTTPS (e.g. through a reverse proxy) or on `localhost`; otherwise Android opens it as a browser tab. In Chrome on Android, with rfscan behind a reverse proxy with HTTPS, choose **Install app** (not **Create shortcut**): the installed app opens without the address bar and with the colors of the page in the system bars. The shortcut keeps the link with the token, which stays the same after restarts (`~/.config/rfscan/web-token` or `--web-token`).

**Behind a reverse proxy** (e.g. nginx with HTTPS and its own login): the page uses a WebSocket at `/ws`, so the proxy must pass WebSocket connections (in nginx `proxy_http_version 1.1; proxy_set_header Upgrade $http_upgrade; proxy_set_header Connection "upgrade";`), must not buffer the audio stream at `/stream.wav` (nginx follows the `X-Accel-Buffering: no` header sent by rfscan; other proxies may need buffering turned off), and the page must be served at the root of a host name (e.g. `https://rfscan.example.org/`), not under a sub-path. With the proxy on the same computer, run rfscan with `--web-gui 127.0.0.1:PORT` and open the page through the proxy with the token (`https://rfscan.example.org/?t=TOKEN`). Never leave such a proxy without its login (e.g. HTTP basic authentication): the page controls the scanner and edits the exclusion and channel files, and the token alone in a link is weak protection on the internet.

## Scanning

There are two scan modes; one of them is used at a time.

**Ranges:** from the [range file](#range-file) and from `--scan-range START-STOP[:STEP][:nfm|am|digi][:bw=BW]` (may be given several times), scanned together in ascending order of their start frequency. Values take the suffixes `k`, `M`, `G`. Examples:

```
--scan-range 144M-146M                 # NFM, 12.5 kHz step
--scan-range 118M-137M:am              # AM, 8.33 kHz step
--scan-range 430M-440M:25k:nfm
--scan-range 118M-137M:8.33k:am:bw=10k
```

**Channels:** `--scan-channels F[:nfm|am|digi][:bw=BW],...`, e.g. `--scan-channels 145.5M,118.1M:am:bw=10k`. Without a list, `--scan-channels` scans all channels from the [channel file](#channel-file-names-and-modes). Channels that fit in one window are checked with a single tuning.

Without a scan mode and without a range in the range file rfscan scans 144-146 MHz, NFM, 12.5 kHz.

**Overlapping ranges are an error:** no frequency may be scanned twice. Two ranges overlap when they have any common point, a shared edge included (`144-145` and `145-146` both contain 145.000), also when one of them is switched off. rfscan names each pair (the line of the range file, the command line or `rfscan.conf`), suggests a fix (start the later range at its first channel above the end of the earlier one, end the earlier one below the start of the later one, or for a range inside another remove it or split the outer one around it) and exits.

### Range file

The ranges can be kept in `~/.config/rfscan/rfscan-ranges.txt` (or `--ranges-file FILE`, also in `rfscan.conf`), read at every start; a missing file is no error. One range per line, `#` starts a comment:

```
# rfscan: ranges
118.000-137.000 8.33k am "Airband"
144.000-146.000 12.5k fm bw=12.5k "2m"
430.000-432.000 12.5k off
433.000-435.000 25k bw=12.5k "LPD"
```

Line syntax: `START-STOP [STEP] [am|fm] [bw=BW] [off] ["name"]`. Only `START-STOP` (MHz) is required; the other fields come in any order before the name, with the suffixes of the command line (`12.5k`). Missing fields are filled as for `--scan-range` (`--step`, `--bw`, `--mode`, the defaults above). `digi` is not a range mode here: mark `digi` channels in the [channel file](#channel-file-names-and-modes). A line that cannot be read, or a range that does not fit the receiver (its frequency range, the window band), gives a warning with its number and is skipped; rfscan never deletes such a line.

- `off` switches the range off in the scan list; rfscan writes and removes it when you switch the range, and writes the name when you name it, leaving every other field and line as it was.
- The ranges of `--scan-range` (command line or `rfscan.conf`) are scanned together with the file. One with the start, stop and step of a file line is that line (its name and `off` come from the file, and switching it writes the file); if its mode or `bw` differ, the command line wins for this session with a warning, and the file is not changed. Any other one exists only in this session: it starts switched on and its switch writes nothing, until you name it, which appends it to the file with all its fields.
- With ranges in the file there is no default 144-146 MHz range. With `--scan-channels` the range file is not used. `--bench` and `--calibrate` do not read it: they measure the `--scan-range` ranges (or the default range).
- A good use: define the ranges you need only now and then in advance and keep them switched off; switch them on from the phone when needed.

**Step and bandwidth** are two separate things. The step is the channel grid (channel n = start + n·step, computed in whole Hz without drift); `bw` is the received bandwidth of a channel: where the detector measures the power and the width of the demodulator filter. An 8.33 kHz step means exactly 25/3 kHz, the airband grid. The step is one of the standard steps 2.5k, 5k, 6.25k, 7.5k, 8.33k, 9k, 10k, 12.5k, 15k, 20k, 25k, 30k, 50k, and `bw` lies between 2.5k and 50k; other values are an error (a number without a suffix is in Hz, so `8.33` is 8 Hz and rfscan suggests `8.33k`). Defaults: in ranges `bw` is equal to the step in every mode, the step is 8.33 kHz for AM and 12.5 kHz for NFM and `digi`; in a channel list `bw` is 8.33 kHz for AM and 12.5 kHz for NFM and `digi`. `--step`, `--bw` and `--mode` set the defaults for ranges and channels without their own. A `bw` smaller than the step leaves gaps between channels (a warning), a `bw` above 25 kHz in FM gives a warning (wideband FM is not supported).

**Windows and passes.** A range is divided into windows: one tuner setting covers the channels that fit in the usable part of the band (`--usable`, default 0.8 of the sample rate; the band edges are attenuated). The tuner is never set on a channel: `--dc-guard N` (default 1) channels on each side of the tuner frequency form a DC zone that the window does not measure; a second pass with shifted windows measures them, and the two passes alternate (`--dc-guard 0` gives a single pass). `--dc-mask` masks FFT bins around DC as well. The FFT size (`--fft-size`) is chosen so that a channel spans several bins.

**Speed and sensitivity.** After every retune rfscan discards `--settle` ms of samples, then measures for `--dwell` ms (default 1 ms). A longer dwell averages more and finds weaker signals, but scans slower.

## Detection and stopping

- **Threshold.** A channel stops the scanner when its SNR (power above the noise floor of its window) reaches `--squelch-snr` dB (default 10). `--squelch-abs dBFS` adds an absolute power threshold. The levels are in dBFS, relative to the full scale of the receiver's converter (not dBm).
- **Strongest channel.** Of several channels above the threshold in one window, the strongest one wins. A channel weaker than its direct neighbor (also an excluded one) is leakage of the neighbor's signal and does not stop the scanner.
- **Confirmation** (`--confirm on|off`, default on). Before stopping, rfscan measures the channel again with the tuner set elsewhere (for about 60 ms). A real signal stays on its frequency; images and spurs of the receiver move with the tuner and are rejected (`rejected` in the console). Cost: about one settle plus 60 ms per hit.
- **States.** LOCKED: the channel is demodulated and played. When the SNR falls below the threshold minus `--hysteresis` (default 3 dB) for 30 ms (on `digi` channels for `--digi-hold` ms, default 120, longer than the gaps between the TDMA bursts of a DMR radio in direct mode), the scanner waits (HANG) for `--pause` seconds (default 2); if the signal returns, it goes back to the channel, otherwise it goes on scanning from the next window.

## Scan list: switching ranges and channels

The ranges of the session (range mode) or the channels (channel mode) can be switched on and off while scanning, without a restart: in the web GUI (the **Ranges** / **Channels** button) and in the TUI (`g`). A switch applies from the next window and is saved at once: `off` in the range file or in the channel file. The list shows only the current mode.

- **Ranges:** start-stop, step, `bw`, mode, name and the **Scan** checkbox. Tapping a row (TUI: `l`) names the range; an empty name removes it. **All** / **None** (TUI: `A` / `N`) switch every range as one write.
- **Channels:** frequency, name, mode, **Scan** and **Rec** (the `rec` of the channel file, as in the history). A text filter (TUI: `/`) narrows the list, and **All** / **None** act on the rows shown. With `--scan-channels` without a list the switches write `off` to the channel file; channels given on the command line all start switched on and their switches last until rfscan ends. A channel added to the channel file while running (e.g. named from the history) is marked *after restart*; `digi` channels without `--digi` or `--digi-tcp` cannot be switched.
- A switched off item is only skipped: windows without a channel switched on are not tuned at all, and the scan speed counts only what is switched on. Switching off the range or channel the scanner is on mutes it at once and goes on scanning. Exclusions and the skipping of `digi` channels stay as they are: switching an item on never brings back an excluded channel.
- **Everything switched off:** rfscan does not stop; it waits without retuning (state IDLE, the page and the console say that nothing is switched on) until something is switched on. At startup the console says how many items are switched off.
- The plan is built at startup from all items, also the switched off ones, so the FFT size follows the narrowest channel of all of them until a restart. Ranges and channels are added or removed by editing the files and restarting rfscan.

## Channel file: names and modes

The channel file (default `~/.config/rfscan/rfscan-channels.txt`, or `--channels-file`) gives names and modes to known frequencies. It is read at every start; rfscan writes it only when you name or delete a channel, mark it `digi` or switch its recording in the web GUI or the TUI. One channel per line, `#` starts a comment:

```
# rfscan: channels
145.500 "CALLING"
118.100 am bw=10k "TOWER"
145.600 fm "REPEATER"
438.800 digi "DMR REPEATER"
145.550 rec "SIMPLEX"
```

Line syntax: `FREQUENCY_MHz [am|fm|digi] [rec] [off] [bw=WIDTH] ["name"]`; the mode, `rec`, `off` and `bw=` in any order before the name, everything except the frequency optional. Names may contain any characters (UTF-8). A line that cannot be read gives a warning with its number and is skipped.

- The name is shown when the scanner stops on the frequency (web GUI, TUI, console, history, activity, `--report`), both when scanning a range and channels. Unknown frequencies show no name.
- The mode of the file applies also while scanning a range: a known `digi` frequency in an NFM range is handled as `digi`. Precedence: the mode in `--scan-channels F:MODE`, then the file, then the range suffix, then `--mode`. The `bw=` of the file sets the demodulator width.
- `rec` marks a channel whose audio is recorded (see [Audio recording](#audio-recording)).
- `off` switches the channel off in the scan list of `--scan-channels` without a list (see [Scan list](#scan-list-switching-ranges-and-channels)); it has no effect in range mode. Naming a channel or switching `digi` or `rec` keeps it.
- In range mode an entry matches the nearest grid channel within half a step, and rfscan listens on that grid channel. An entry farther than 1% of the step from the grid (e.g. `433.450` in `433.420M-433.470M` with a 12.5 kHz step) gives a warning at startup: choose the range start or step so that the grid includes it.

**Deleting a channel.** **Delete** in the channel sheet of the web GUI (tap an entry of the history or the activity log), or `d` on a detection history row or on the activity screen in the TUI, removes the channel from the file after a confirmation: its name, `digi` and `rec` are gone at once, its recordings stay. **Also delete from Activity** (TUI: `Tab` in the popup) deletes its activity log entry too. For a channel without a name, `digi` or `rec` in the file, the same button or key deletes only its activity log entry.

## Exclusions

Frequencies you do not want to stop on (interference, digital data, constant carriers) go to the exclusion file (default `~/.config/rfscan/rfscan-exclude.txt`, or `--exclude-file`), one per line, with an optional note as a comment:

```
# rfscan: exclusions
144.000       # receiver carrier
433.920       # data bursts
```

In the web GUI **Exclude** excludes the current frequency: a sheet asks for an optional note and the duration, and **Also ±N adjacent channels** takes the adjacent channels too (`--exclude-wide N` on each side, default 2; not available for an activity log entry outside the scanned ranges and channels). **Undo** undoes the last exclusion; the file is written at once. A timed exclusion, for 10, 30 or 60 minutes, is not written to the file, ends by itself and is gone after a restart. The **Exclusions** tab lists them (a timed one with the minutes left); tapping one edits its note (only that line's comment in the file changes), keeps a timed one for good (written to the file with its note) or deletes it.

In the TUI `x` and `X` exclude the frequency (with the adjacent channels), a popup asks for the note, `Tab` in it chooses a timed exclusion, and `u` undoes the last one. Both work also on a selected detection history row and on the activity screen (there `X` only for an entry in the scanned ranges and channels). The `e` screen lists the exclusions (the timed ones first), `Enter` edits a note, `d` removes one after a confirmation and `s` keeps a timed one for good. `--exclude F,...` adds temporary exclusions for this run only. An exclusion applies to the frequency in every range and channel list.

## Activity log

rfscan counts how many seconds of audio it played on each frequency (only while LOCKED, not in the pause). The log is `~/.config/rfscan/rfscan-activity.txt` (or `--activity-file`), cumulative across runs, saved every 30 s and at exit:

```
145.500:140.4s hits=7 last=2026-10-13T14:02:11 mode=nfm
438.800:12.0s hits=2 last=2026-10-13T13:40:03 mode=digi
```

`rfscan --report` prints it as a table sorted by time (frequency, mode, name, time, hits, last). The Activity tab of the web GUI and the activity screen (`a`) in the TUI show it too; there you can sort it by any column, name a channel (saved to the channel file, also as `digi`), exclude it, delete it (a saved channel from the channel file, see [Channel file](#channel-file-names-and-modes), otherwise its log entry), or clear the whole log. `--activity-reset` moves the old log to `.bak` and starts from zero.

## Airband channel numbers (8.33 kHz)

In the airband (118-137 MHz) rfscan shows channel numbers as used by pilots, controllers, AIP and charts, not the actual transmit frequencies. On the 8.33 kHz raster they differ: the channel `118.035` is transmitted on 118.0333 MHz, `126.855` on 126.8500 MHz. The web GUI and the lock screen of the TUI show both, e.g.

```
118.035 MHz
frequency: 118.0333 MHz  (8.33 kHz channel)
```

The 8.33 kHz raster is the default. Channels that stay on the 25 kHz raster (e.g. distress and SAR) are marked in the channel file by writing their 25 kHz number:

```
121.500 am "GUARD"
123.100 am "SAR"
```

You can type channel numbers everywhere (channel file, exclusion file, `--exclude`, `--scan-channels 118.035M:am`): an airband value with at most three decimal places is a channel number, a value with four or more decimal places (`118.0333`) is an actual frequency. Entries added from the web GUI or the TUI are written as channel numbers.

## Audio

The audio chain: demodulation, FM de-emphasis (`--deemph`, default 75 µs, `off`), a band-pass filter (`--audio-band`, default 300-3000 Hz, removes subaudible tones), AGC (`--agc on|off`, target levels `--agc-target` for NFM and `--agc-target-am` for AM, maximum gain `--agc-max-gain`), speech noise reduction, a limiter and short fades at the start and end of a transmission. The result goes to the browsers ([web GUI](#web-gui)), to the recordings and to the local output. `--local-audio off` turns the local output off, as on a [server](#running-rfscan-as-a-server) or a computer without a sound card; `--audio-device NAME` chooses it (the list is in `--list-devices`).

**Noise reduction.** The analog audio (AM and NFM) goes through speech noise reduction (RNNoise, through the `nnnoiseless` crate). It is on by default and works best on AM, where there is more noise than on NFM. Digital (`digi`) channels never go through it.

| Control | Option | Web GUI | TUI key |
|---|---|---|---|
| on / off | `--nr rnnoise` / `--nr off` | the **NR** button | `n` |
| strength | `--nr-strength PERCENT` (0-100, default 60) | `−` / `+` next to it | `<` / `>` (or `,` / `.`), steps of 10% |

The strength mixes the denoised audio with the original: 0% is half of each, 100% the denoised audio only. The reduction delays the audio by 10 ms.

## Digital voice through DSD-FME

rfscan does not decode digital signals. On channels in `digi` mode it sends the raw FM discriminator to DSD-FME, which decodes the voice and sends it back to rfscan over UDP; rfscan plays it in the web GUI and on its local audio output, mixed with the analog channels. The noise reduction does not apply to the decoded voice.

A `digi` channel is marked in the channel file (`438.800 digi "DMR REPEATER"`) or on the command line: `--scan-channels 438.8M:digi`, `--scan-range 438M-439M:digi`, `--mode digi`. In the web GUI tapping an entry of the history or the activity log and switching on its `digi` mode marks the channel in the channel file, as do `[l]` and then `[Tab]` on the activity screen of the TUI (the name is optional then); the change applies at once. Without `--digi` or `--digi-tcp`, `digi` channels from the channel file are skipped, and an explicit `digi` on the command line is an error.

### DSD-FME started by rfscan (`--digi`)

```
rfscan --scan-range 438M-439M --digi --dsd-fme C:\Radio\dsd-fme\dsd-fme.exe
```

rfscan starts DSD-FME in the background (without a window) and stops it on exit. Without `--dsd-fme` it looks for `dsd-fme` in `PATH`; if it is not found, rfscan exits with a message. The decoder is DSD-FME's auto detection (`-fa`: DMR, P25 phase 1, D-STAR, X2-TDMA, YSF); other systems and DSD-FME options go to `--dsd-fme-args`, e.g. `--dsd-fme-args "-fn"` for NXDN96 or `--dsd-fme-args "-fa -G group.csv"` for talkgroup names. The input, the output and the event log are always set by rfscan.

On Linux DSD-FME is built from source with its vocoder library mbelib (read the patent notice in the [mbelib README](https://github.com/lwvmobile/mbelib#readme) first). On Debian 13, including a Raspberry Pi:

```
sudo apt install cmake libpulse-dev libsndfile1-dev libfftw3-dev liblapack-dev libusb-1.0-0-dev librtlsdr-dev libncurses-dev libcodec2-dev
git clone https://github.com/lwvmobile/mbelib
cd mbelib && git checkout ambe_tones && cmake -S . -B build && cmake --build build -j4 && sudo cmake --install build && sudo ldconfig && cd ..
git clone https://github.com/lwvmobile/dsd-fme
cd dsd-fme && cmake -S . -B build && cmake --build build -j4 && sudo cmake --install build && cd ..
```

This installs `dsd-fme` to `/usr/local/bin`, where rfscan finds it without `--dsd-fme`.

DSD-FME's console output goes to `~/.config/rfscan/dsd-fme.log`; while the scanner is on a `digi` channel, the TUI shows its last lines in a window over the detection history (e.g. ` SLOT 1 TGT=1234 SRC=567 Group` for DMR). The event log of finished calls is in `~/.config/rfscan/dsd-fme-events.log`. `--dsd-fme-logs DIR` puts both files in another (existing) directory: needed when several rfscan instances run with `--digi`, e.g. one configuration file per receiver with its own `dsd-fme-logs`, `activity-file` and `device`. If DSD-FME exits during scanning, rfscan restarts it (at most 3 times per minute); the `DIGI` line of the web GUI, the `[ DIGI ]` line on the TUI lock screen and the `digi` statistic show its state and whether its voice is playing.

### DSD-FME started by hand (`--digi-tcp`)

For DSD-FME on another computer, or with your own settings. **Start order: rfscan first, then DSD-FME.**

1. rfscan with the digi output (listens from startup, a port alone means `127.0.0.1`) and, for the voice, a UDP port:

   ```
   rfscan --scan-range 438M-439M --digi-tcp 7355 --digi-audio-udp 23456
   ```

2. DSD-FME as the client, sending its voice to rfscan:

   ```
   dsd-fme -fa -i tcp:127.0.0.1:7355 -o udp:127.0.0.1:23456
   ```

The discriminator stream is PCM s16le, mono, 48 kHz, continuous (about 96,000 B/s): silence outside `digi` channels, the discriminator during a transmission on a `digi` channel. Disconnecting and reconnecting DSD-FME does not interrupt scanning. The voice sample rate is estimated from the stream; give it as `--digi-audio-udp 23456:8000` if needed. Without `--digi-audio-udp`, DSD-FME plays the voice itself. The stream level is changed with `--digi-gain dB`.

## Audio recording

```
rfscan --scan-range 144M-146M --record-dir D:\Radio\recordings
```

records the audio of the channels marked `rec` in the [channel file](#channel-file-names-and-modes). A channel is marked (or unmarked) with **Record audio** in the entry sheet of the web GUI, or with `r` on a detection history row or on the activity screen in the TUI; the change is saved to the channel file and applies at once, also during a transmission. A ✓ in the `rec` column of the history and the activity list shows the marked channels, and `REC` in the header while a file is being written.

- **Directory.** `--record-dir DIR` (also in `rfscan.conf`) must exist: rfscan does not create it, and a missing one is an error at startup. Without the option nothing is recorded (`r` only says so). Each channel gets its own subdirectory: the frequency (in the airband the channel number), then the name with spaces as `_`, without characters Windows does not allow in file names and with accented letters written in plain ASCII, e.g. `145.550-SIMPLEX` or `433.450-Lodz_R1`. Renaming a channel starts a new subdirectory; the old recordings stay where they are.
- **Files.** One WAV file per transmission, named by its local start time, e.g. `20261025-143012.wav`. A return of the signal during the pause (`--pause`) continues the same file, and the silence of the pause is not recorded. The format is the audio of the web GUI: 8 kHz mono G.711 μ-law (about 29 MB per hour of audio) after the 300-3000 Hz filter, with the noise reduction, and on `digi` channels the voice decoded by DSD-FME. It plays in common players (Windows, VLC, Audacity).
- **Safety.** The file is written by a thread of its own, so a slow disk never slows down scanning. Its header is updated every few seconds, so a file left by a crash or a power cut still plays. When the disk of `--record-dir` is more than 90% full, rfscan closes the file, pauses recording with a warning and resumes by itself when the usage drops below 90%; the `rec` statistic shows `off` (no `--record-dir`), `on` or `paused`.

**Listening and deleting.** The recordings are listed per channel: the **Recordings** tab of the web GUI and `w` in the TUI show the channels (newest recording first), and a channel shows its files (at most the newest 500; older ones stay on the disk). The list is read at startup, and every new recording appears in it at once. The directory is read again when the tab or screen is opened and every 60 s, so files deleted or added outside rfscan (e.g. in a file manager) leave or join the list.

- In the web GUI **▶ play** plays a file in the browser (independent of the scanner audio), **✕ del** deletes it after a confirmation. The red **Delete all** button in the header deletes, after a confirmation, all the recordings, or on a channel's file list all the recordings of that channel, also the older ones that are not listed (the confirmation then names their number).
- In the TUI `Enter` on a channel shows its files, `Enter` on a file plays or stops it on the local audio output, `d` deletes it after a confirmation, `D` deletes all the recordings (on the channel list) or all the recordings of the channel (on the file list) after a confirmation, `Esc` goes back. While a file plays, the scanner audio is muted (scanning and recording go on) and `▶ PLAY` is shown in the header; with `--local-audio off` there is no local output and the TUI only says so.
- Only files inside `--record-dir` can be deleted, never the one being recorded; a channel subdirectory left empty is removed. Delete all skips the file being recorded and leaves other files and `--record-dir` itself in place. The log has a `REC DEL` line for each deleted file, and for Delete all one line with the directory and the number of deleted files.

## Console mode and log file

By default rfscan writes events and the log to the console (without `--tui`; the web GUI runs next to it): each event line starts with the local time, e.g.

```
15:38:12  LOCKED    145.500 MHz  NFM   RSSI  -61.2 dBFS  noise  -88.0 dBFS  SNR  26.8 dB  (window B1)  "CALLING"
15:38:13  locked    145.500 MHz  RSSI  -62.0 dBFS  noise  -88.1 dBFS  SNR  26.1 dB  AGC +4.0 dB ...
15:38:16  HANG      145.500 MHz  SNR   9.1 dB  (signal 3.9 s, max RSSI -60.9 dBFS, max SNR 27.4 dB, pause 2.000 s)
15:38:18  SCANNING  (pause of 2.010 s elapsed, resuming from window B2)
```

`locked` is repeated every second during a transmission, `status` (scan speed, overflows) right after the start and then every 30 s, `rejected` marks hits rejected by the confirmation. On a terminal the lines are colored (LOCKED green, HANG yellow, rejected hits and the status dimmed); in a redirected output and in the log file there are no colors.

`--console-level` limits what reaches the console: `error` only errors, `warn` also warnings, `info` also the detected transmissions and the session start and end, `debug` (default) everything. The web GUI link is printed at every level, and the log file keeps its own `--log-level`. Text that a receiver driver prints by itself (e.g. `Found Rafael Micro R828D tuner`, or `O` for a stream overflow) cannot be filtered.

`--log FILE` appends a log with the date and time of every line: with `--log-level info` (default) the transmissions and the session start and end, with `--log-level debug` everything, including the window list of the scan plan. `--duration SECONDS` ends the run after the given time.

## TUI

`--tui` starts the text interface instead of the console log, an option for working at the computer rfscan runs on (it needs a terminal as the output; the web GUI keeps running next to it). The layout adapts to the window size: from about 100x30 the frequency is shown in a large font, down to 80x24 in a compact layout. The scanning screen shows the range, the position in it, the mini-spectrum of the current window and the statistics; the lock screen shows the frequency, the name, the SNR bar with the thresholds and the measurements; below is the detection history.

| Key | Action |
|---|---|
| `q`, Ctrl+C | quit |
| `p` | pause scanning |
| space | skip the current signal once |
| `x` / `X` | exclude the current frequency (with adjacent channels), with an optional note; `Tab` in the popup: for good or for 10 / 30 / 60 min |
| `u` | undo the last exclusion |
| `+` / `-` | squelch threshold |
| `m` | mute |
| `n`, `<` / `>` | noise reduction on/off, strength |
| `a` | activity screen (`←` / `→` sort column, `s` reverse the order, `l` name a channel, `Tab` in the popup: `digi`, `r` record its audio on/off, `x` / `X` exclude (with adjacent channels), `d` delete the channel or, when it is not saved, its log entry, `c` clear the log) |
| `e` | exclusions screen (`Enter` edit the note, `d` remove after a confirmation, `s` keep a timed exclusion for good) |
| `w` | recordings screen, with `--record-dir` (`Enter` a channel's files, `Enter` play / stop a file, `d` delete it, `D` delete all, `Esc` back) |
| `g` | scan list (ranges or channels): space switches the selected row, `l` names it, `A` / `N` all on / off; channels also `r` record on/off and `/` filter; `g` / `Esc` back |
| `Tab` | select a detection history row (arrows move, `l` name the channel, `r` record its audio on/off, `x` / `X` exclude it (with adjacent channels), `d` delete it as on the activity screen, `Tab` / `Esc` back) |

## IQ recording

```
rfscan --scan-channels 145.5M --record-iq C:\Radio\iq --sample-rate 3M
```

records the raw IQ stream around one channel to WAV files in the given (existing) directory until Ctrl+C or `--duration`. Only one frequency, and only with `--scan-channels`; nothing else runs meanwhile (no detection, audio or TUI). The receiver is tuned as for scanning that channel, with the tuner frequency next to it, so the channel is a little off the center of the recording and the DC spike is outside it.

The files open in SDR#, HDSDR, SDR++ and similar programs: I and Q are the left and the right channel in the receiver's own sample format (16-bit on an Airspy, 8-bit on an RTL-SDR), the center frequency and the sample rate are inside the file (the SDR#/HDSDR `auxi` chunk) and in its name, e.g. `rfscan_20261020_144341Z_145481250Hz_IQ.wav`. A WAV file holds at most 4 GB, so a long recording continues in further files. Mind the size: 6 MSps in 16 bits is 24 MB/s (4 GB in under 3 minutes); a lower `--sample-rate` gives smaller files. Lost samples (overflows) are reported at the end.

## Configuration file

Options you give at every start can be kept in `rfscan.conf`. `rfscan --gen-conf` writes it with all options, each with its description and its default commented out (`rfscan --gen-conf FILE` writes it elsewhere; the directory must exist). An existing file is overwritten. Uncomment and change what you need:

```toml
gain = "agc=true,VGA=7"
settle = 20
scan-range = ["144M-146M", "430M-440M:25k"]
squelch-snr = 12
digi = true
dsd-fme = 'C:\Radio\dsd-fme\dsd-fme.exe'
dsd-fme-args = "-fa -G group.csv"
web-gui = "0.0.0.0:7373"
web-token = "a-long-secret"
```

Keys are the long options without `--`, values use the command line syntax, options given multiple times are lists, switches are `true`/`false`. Windows paths go in single quotes (no escapes). Command line options take precedence: an option given on the command line replaces the file value completely (also a list), and so does an option it excludes (`--scan-channels` drops the file's `scan-range`). `--config FILE` loads another file (e.g. one per receiver), `--no-config` none. One-time actions (`--list-devices`, `--report`, `--bench`, `--calibrate`, `--record-iq`, `--activity-reset`, `--power`, `--duration`, `--gen-conf`), the choice of the file itself (`--config`, `--no-config`) and the temporary `--exclude` are allowed only on the command line. In `dsd-fme-args` you can give any DSD-FME options (e.g. a decryption key); rfscan always adds its own input, output and event log after them.

## Files

rfscan keeps its files in `~/.config/rfscan` (on Windows `C:\Users\USER\.config\rfscan`; on Linux `$XDG_CONFIG_HOME/rfscan` when `XDG_CONFIG_HOME` is set). The directory is created when the first file is saved, and the paths are printed at startup.

| File | Contents | Option |
|---|---|---|
| `rfscan-channels.txt` | channel names, modes, bandwidths, `rec` and `off` marks | `--channels-file` |
| `rfscan-ranges.txt` | ranges with step, bandwidth, mode, name and `off` | `--ranges-file` |
| `rfscan-exclude.txt` | excluded frequencies with notes | `--exclude-file` |
| `rfscan-activity.txt` | activity log (`rfscan --report`) | `--activity-file` |
| `rfscan.conf` | options used at every start | `--config` |
| `web-token` | the web GUI token (created at the first start) | `--web-token` |
| `dsd-fme.log`, `dsd-fme-events.log` | DSD-FME console and call log (with `--digi`) | `--dsd-fme-logs` |
