# CamBridge

Use an Android phone as a webcam on Linux, at 1080p or whatever the camera supports. Everything is Rust: the phone app is a pure NativeActivity with no Java.

```
phone:  Camera2 (NDK) ──► SurfaceTexture ──► GL: rotate/crop/mirror ──► MediaCodec H.264 ──► TCP :4757
                                                            └──► screen preview + egui UI
PC:     TCP ──► openh264 decode ──► I420 (+rotate/mirror/fit) ──► v4l2loopback /dev/video10
```

Over USB the PC reaches the phone through `adb forward`. Over Wi-Fi the phone broadcasts a UDP beacon on :4758 and the PC finds it on its own. Ports 4757/4758 stay clear of DroidCam's 4747, so both apps can be installed.

## Layout

| Path | What |
|---|---|
| `proto/` | Wire protocol: text handshake + length-prefixed Annex-B frames |
| `android/` | The phone app (`libcambridge.so`, NativeActivity) |
| `linux/` | `cambridge` client binary |
| `build-apk.sh` | Builds and signs the APK with the SDK tools; no Gradle |

## Setup (Linux)

```sh
sudo pacman -S v4l2loopback-dkms v4l2loopback-utils android-tools nasm
echo v4l2loopback | sudo tee /etc/modules-load.d/v4l2loopback.conf
echo 'options v4l2loopback devices=1 video_nr=10 card_label="CamBridge" exclusive_caps=1' \
  | sudo tee /etc/modprobe.d/v4l2loopback.conf
sudo modprobe v4l2loopback
```

Browsers (Chrome, Firefox) only list the device when `exclusive_caps=1` is set.

```sh
cargo build --release          # builds only the Linux client
cp target/release/cambridge ~/.local/bin/
```

## Build the phone app

You need the following under `~/Android/Sdk` (or set `ANDROID_HOME`):
- an NDK under `ndk/<version>`
- `build-tools/<version>`
- `platforms/android-<N>`

You also need a JDK for `apksigner`, plus `rustup target add aarch64-linux-android`.

```sh
./build-apk.sh             # -> build/cambridge.apk
./build-apk.sh --install   # also adb install + launch
```

Android 9 (API 28) or newer. The Android package is `dev.yurareru.cambridge`. On first launch the app asks for camera permission.

## Phone app

The full-screen preview shows the same crop, rotation and mirroring as the outgoing video. The grid and controls appear only on the phone. Tap the picture to close an open control or hide and show the buttons.

- **DIM** turns the display black while the camera keeps streaming. Tap anywhere once to restore the preview. That tap won't activate a button. CamBridge keeps the display awake while in the foreground, even without a connected PC. The power button still locks the phone.
- **STOP** closes the camera and ends the stream. Tap **START** to use the camera again.
- **•••** opens settings, including frame rate, bitrate, mirror and grid lines. Swipe up for more options.
- The bottom toolbar switches cameras and adjusts the torch, white balance, exposure compensation, focus, rotation, aspect ratio, resolution and zoom. Unavailable controls are greyed out.

| Setting | Options |
|---|---|
| Camera | Each camera the phone exposes (Back, Front, Back 2, ...) |
| Aspect ratio | 1:1, 4:3, 16:9, 16:10 |
| Resolution | 480p, 720p, 1080p, 1440p (the short side). Sizes the camera can't deliver at the chosen frame rate are greyed out |
| Rotation | **Auto** follows the phone. **Portrait** and **Landscape** fix it, either way up |
| Frame rate | 30 fps by default. The camera determines available rates in regular sessions. |
| Bitrate | 1–30 Mbit/s, applied live |
| Mirror | Flips the picture left-right. Off by default, also for the front camera, so text reads correctly |

The picture is portrait when the phone shows portrait (1080p 16:9 becomes 1080x1920), so rotating with **Auto** changes the stream size. The camera mode is chosen to keep the widest view: 16:10 is cropped from the 4:3 sensor mode, not from 16:9.

The phone saves picture settings across launches. DIM and the torch start off. The top left shows connection status and the Wi-Fi address while waiting for a PC.

## Use

Camera, aspect ratio, resolution, frame rate, bitrate, orientation and mirroring are set on the phone. The flags below change the phone's settings once, when the client starts, as if you had pressed those buttons; the phone keeps them afterwards. Leave a flag out to keep the phone's setting. Changes made on the phone later win, including across reconnects.

```sh
cambridge                            # USB if a device is on adb, else Wi-Fi discovery
cambridge --wifi                     # Wi-Fi discovery even if the phone is on adb (charging)
cambridge --ip 192.168.1.23          # Wi-Fi, explicit
cambridge -c front                   # back, front, external, or a camera id from --list
cambridge --res 720 --fps 24         # short side: 480, 720, 1080 or 1440
cambridge --aspect 4:3               # 1:1, 4:3, 16:9 or 16:10
cambridge --orientation portrait     # auto, portrait or landscape
cambridge -b 12                      # 12 Mbit/s
cambridge -r 180                     # extra rotation on the PC (0/90/180/270)
cambridge -m                         # extra mirroring on the PC
cambridge --list                     # cameras, output sizes, fps ranges
```

The picture arrives already rotated, cropped and mirrored as the phone shows it. `-r` and `-m` are applied on top of that, for when the phone's own settings aren't enough.

Then choose **CamBridge** in the browser, OBS, Zoom and so on. To check it locally, run `mpv av://v4l2:/dev/video10` or `ffplay /dev/video10`.

The client reconnects on its own if the phone sleeps, leaves the app or drops off Wi-Fi. Over USB it also brings the app back to the foreground. A request that can't work (unsupported size, fps or camera) stops the client with the list of what the phone supports.

On weak Wi-Fi the phone drops frames when the send queue stays backed up for more than 0.5 s, then restarts on a fresh keyframe, so delay stays bounded instead of growing. If the picture keeps freezing, the link is slower than the bitrate: lower it on the phone or with `-b`.

The picture size can change while streaming, for example when you rotate the phone. `/dev/video10` follows it, unless an app has the camera open: v4l2loopback keeps the size fixed then, so `cambridge` scales the new picture into the old size with black bars. The device switches to the new size once that app closes the camera.

## Limits

- **Video only.** The phone mic is not streamed.
- **Foreground only.** Android blocks background camera use unless the app runs a foreground service, and that needs Java. The app keeps the screen on while it is open.
- **arm64 only.** Covers every phone from roughly the last 8 years.
- **Baseline H.264.** openh264 handles Baseline reliably, so the app asks the encoder for it. If an encoder ignores the request, the client logs the profile it got.
- **Encoder limits aren't known up front.** The resolution buttons only check the camera. If the encoder rejects a size (most likely 1440p in portrait), the stream stops, the phone shows the error, and the PC keeps retrying until you pick a lower resolution.
- **One stream at a time.** A second client gets `ERR busy`; `--list` still works while streaming.
- **No authentication.** While the app is open, anyone on the same Wi-Fi can connect to it, the same as DroidCam. The phone shows **• LIVE** and the PC's address while someone is streaming.

## Protocol

Version 2 (`PCAM2`). The phone and the client must speak the same version, so update both together.

```
client -> phone   PCAM2 stream [camera=back|front|external|<id>] [aspect=1:1|4:3|16:9|16:10]
                               [res=480|720|1080|1440] [fps=30] [bitrate=8000000]
                               [orientation=auto|portrait|landscape] [mirror=0|1]
                  PCAM2 list
phone  -> client  OK width=1920 height=1080 fps=30 camera=0 facing=back
                  ERR <msg>    transient (busy, app not in front, ...); client retries
                  FAIL <msg>   the request can't work (size/fps/camera); client exits
frames            [u32 BE len][i64 BE pts_us][u8 flags: 1=config 2=key][Annex-B access unit]
beacon (UDP)      PCAM2 beacon port=4757 name=<model>
```

Omitted `stream` keys keep the phone's setting. `OK` gives the initial size only: when it changes, a config frame with the new SPS/PPS precedes the first frame at the new size. `list` replies with text lines and closes the connection.

## Debugging

```sh
adb logcat -s cambridge    # app log: camera/encoder selection, rotation, SPS profile, drops, errors
```
