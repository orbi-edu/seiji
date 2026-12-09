# Viewer performance: what we measured and what we found

This document records how the viewer spends its time, what made it slow or broken, and what is still open. Each finding gives the symptom, the cause, the evidence and the fix. The numbers come from the tools in [How to measure](#how-to-measure). "Local" is a simulator on a developer's Mac (shared mode); "the production host" is a Seiji host under `os_user` isolation, reached over the internet with a round trip of about 140 ms.

## Contents

- [Where the time of a tap goes](#where-the-time-of-a-tap-goes)
- [Findings](#findings)
- [Open problems](#open-problems)
- [What does not help](#what-does-not-help)
- [How to measure](#how-to-measure)

## Where the time of a tap goes

A tap's way to the screen, p50 in ms, from the [viewer diagnosis](mcp.md#the-viewer-diagnosis) (Tern's browser, 60 fps):

| Stage | Local, before the fixes | Local, after | Production host, before | Production host, after |
|---|---|---|---|---|
| Upload (page → daemon) | 1 | 3 | 64 | 71 |
| In server (op lock, pacing) | 0 | 0 | 0 | 0 |
| Device (helper → app drew → captured) | 48 | 40 | 39 | 38 |
| Encode | 3 | 3 | 6 | 6 |
| Server and network down | 0 | 0 | 65 | 73 |
| Decode | 120 | 37 | 131 | 54 |
| **Total** | **173** | **81** | **305** | **243** |

Stages are p50s of their own, so they do not add up to the total exactly.

In Chrome the decode stage is about 2 ms, so a local tap takes about 46 ms there.

What is left on the production host is mostly the link: the upload and the way down are each about half the round trip. Seiji adds under 1 ms. Only a host closer to its users makes them shorter.

## Findings

### 1. Typed accents went to an "Allow Paste" prompt

- **Symptom:** typing Portuguese in the viewer lost words, and the screen stopped on a prompt.
- **Cause:** the page sent every character a US keyboard has no key for through the clipboard (AXe, then ⌘V). iOS asked the app to *Allow Paste*, and the keys typed meanwhile went to the prompt.
- **Evidence:** "um ação dois não tres" came out as "um tres", with the prompt on screen.
- **Fix:** accented letters and a few symbols are typed with Option and a dead key, as on a Mac's US keyboard. Only emoji and other scripts use the clipboard. (#29)

### 2. Refresh frames corrupted the picture

- **Symptom:** after a slow moment on the link, the picture showed artifacts.
- **Cause:** a viewer that skipped frames resumed at a *refresh frame*, a delta frame made from a long-term reference. With the page's acknowledgements delayed, the decoders did not have the reference the encoder used.
- **Evidence:** six stalls of the page's acknowledgements (a proxy held them for 600 ms) in a 40 s run gave 151 damaged frames in Chrome and 1142 in Tern. Resuming at keyframes gave none.
- **Fix:** long-term references and refresh frames are gone. A congested viewer resumes at a keyframe. (#33)

### 3. WebKit's decoder held 7 frames

- **Symptom:** Safari and Tern were about 120 ms slower than Chrome on the same link, and 240 ms at 30 fps.
- **Cause:** WebKit's WebCodecs decoder outputs a frame only once the stream has as many frames after it as the SPS declares references. With long-term references and low-latency rate control, the encoder declared 6.
- **Evidence:** rewriting `max_num_ref_frames` to 1 in the page cut the decode stage from 120 ms to 37 ms. Rewriting `max_dec_frame_buffering` alone did nothing.
- **Fix:** the encoder asks for one reference frame (`ReferenceBufferCount`). The two temporal layers stay. (#33)

### 4. A decoder that holds frames looked like a slow link

- **Symptom:** after a short stall, Safari and Tern fell into one keyframe a second, at 1–7 fps.
- **Cause:** a decoder that holds frames cannot acknowledge them until more frames come. The daemon counted the held frames as in flight, judged the viewer congested, and sent no more frames.
- **Evidence:** after each stall the page had acknowledged all but its last frames, and the daemon kept waiting for them.
- **Fix:** the page measures how many frames its decoder holds and sends `{"t":"decoder","hold":n}`. The daemon judges lag past them, and resumes once all but the held frames are shown. (#33)

### 5. A still screen did not show its last picture in WebKit

- **Symptom:** a page that opened on a still screen stayed on "Connecting…".
- **Cause:** a still screen sends no more frames, so the decoder kept the last ones.
- **Fix:** when the screen goes still, the helper encodes the last picture 2 more times. (#33) Finding 8 made the count follow the stream.

### 6. The production host's encoder made only keyframes

- **Symptom:** on the production host the stream froze for seconds while the device kept drawing.
- **Cause:** with `ReferenceBufferCount` 1, that host's H.264 encoder (`com.apple.videotoolbox.videoencoder.h264.rtvc`) made every frame an IDR, about 25 KB each against 4–6 KB for a delta frame. Rate control skipped every other one, the congestion logic cut the bitrate to its floor, and the stream stalled. A local Mac makes delta frames with the same settings and the same encoder ID.
- **Evidence:** the helper's lines in the [viewer trace](mcp.md#the-viewer-trace) counted 100 keyframes and 0 delta frames in a row, none asked for. In the page, 120 of 120 frames were NAL type 5.
- **Fix:** after 10 keyframes in a row that nobody asked for, the helper tries 2 reference frames, then the encoder's own choice. On the production host it moved to 2, and the stream went back to delta frames. (#35)

### 7. The helper's view of the stream existed only on the host

- **Symptom:** finding 6 could not be seen from outside the host.
- **Fix:** while the viewer trace is on, every helper writes its debug lines, and the trace keeps them as `helper` lines. Each encoder session writes its encoder ID. Diagnosis reports go to a file and survive restarts. (#34, #35)

### 8. With 2 reference frames, the last picture before a pause showed up to 1 s late

- **Symptom:** in a [session recording](mcp.md#session-recordings) on the production host, the slowest keys spent about 1 s in decode, and the viewer diagnosis counted decoder stalls of about 1 s.
- **Cause:** WebKit's decoder holds one more frame than the stream's reference frames. After the fallback of finding 6, that host's stream has 2, so the decoder holds 3, but the helper still sent 2 repeats. The rate control also skips some of them, mostly right after a keyframe. The last picture before a pause then waited for the next change.
- **Evidence:** the frames read just before the device paused for 1.1 s were shown 1.1 s later, just after the next one came. Locally, with 2 reference frames, 92 % of the frames in Tern waited for exactly 3 more. The helper's lines show `the encoder skipped a frame` right after repeats were sent.
- **Fix:** the helper repeats the last picture as many times as the decoder holds (one more than the session's reference frames, 7 with the encoder's own choice), and sends a skipped repeat again, up to twice as many more. (#39) On the production host, keys went from 704 to 358 ms at p50 and from 1689 to 904 ms at p95 in a recording of the diagnosis, and the slowest key from 2151 to 1192 ms, almost all of it the device.
- **Then:** the repeats themselves still waited in the decoder through each pause of the device, and the diagnosis, the page's answers and the recording's stalls took them for new pictures: a device pause showed as decoder time. The helper now marks repeats (bit 4 of its frame flags, bit 1 of the page's), and none of them count a repeat as an answer or the end of a stall.

### 9. A WebKit page could stay on its first frames

- **Symptom:** on the production host, 5 of 6 new viewers in Tern showed no picture; their recordings showed the server writing 2 frames and skipping the rest.
- **Cause:** a page measures its decoder's hold only after 30 frames came out, and the daemon took an unmeasured page to hold none. WebKit's decoder kept the first 2 frames for more to come, so the page acknowledged nothing; the daemon judged it congested and waited for those acknowledgements before it sent anything more.
- **Fix:** until a page has measured its decoder, the daemon takes it to hold 8, the most WebKit's holds; the page sends its first measurement whatever it is, so a Chrome page goes to 0.

## Open problems

### Keys are slow on the production host's simulator

While keys come, the simulator on the production host drops from 60 fps to 20–26 fps, and a key takes about 100 ms (p50) to 2.3 s (p95) to show. A burst of keys 30 ms apart builds a queue of about 1.3 s. Every kind of key does it, Shift and F13 too, not only text. Taps on the same device cost 38–45 ms and keep 60 fps. The daemon and the link add under 1 ms to each key: the time is spent between the helper sending the key and the app drawing it.

| Keys 100 ms apart | Local, iOS 26.5 | Local, iOS 27.2, same model | Production host, iOS 27.2 |
|---|---|---|---|
| Device stage, p50 | 27 ms | 30 ms | 935 ms |
| Simulator fps | 60 | 58 | 24 |

A recording shows the device itself pausing: during a burst of keys the helper made no frame for 1.1 s, because the screen did not change. Keys and touches go through the same HID connection of the helper, so the cost is in the simulator's handling of key events, not in sending them. The helper's `key down|up … parse+send=` debug lines measure the send itself.

Not the cause: the iOS version, the device model, the text field (keys with no focused field cost the same), the network, the daemon and the encoder. The host was idle (one lease).

The device's own logs point at the push daemon. On the production host, `apsd` reconnects to the push service about 13 times a second: TLS connects, then it asks the host for the device's certificate, gets `Could not get certificate from simulator … MobileActivation … "Failed to create reference key."`, closes and tries again. A local simulator connects once. The loop floods `cfprefsd`, which every app asks for its preferences: 1779 errors a second on the production host against about 0 locally. The keys wait for it: during a burst of 40 keys, Safari locally handled each key as it came, with no preference reloads; on the production host it began 1 to 5 s late, with about 1300–1500 reloads from `cfprefsd`, some 35–50 for each key. Taps ask for far fewer preferences.

Stopping `apsd` in the device (`simctl spawn <udid> launchctl bootout system/com.apple.apsd`, now done at every boot: `ios.stopPushDaemon`) cut the `cfprefsd` errors on the production host from about 1500 to 1 a second, near the local figure. It helps the keys only in part: in the same burst, Safari began 1.1 s late instead of 5.2 s (the 5.2 s from one run on a new device), and still reloaded its preferences from `cfprefsd` some 1650 times, about 40 for each key, where a local simulator reloads none. So `apsd` adds load, but the main cost is that the production host's simulators keep no preference cache. The suspect for both is the same: under `os_user` the simulator runs as a tenant account that never logged in, so the host cannot create the key `apsd` asks for, and the preference cache, which lasts only while change notices reach the process, may never hold. A device in a tenant account with a login session, on the same host, tells.

## What does not help

- **Rewriting the SPS in the page.** Changing `max_dec_frame_buffering` did not shorten WebKit's decoder. Changing `max_num_ref_frames` did, but the stream must then really use one reference, so the encoder has to make it so.
- **A WebAssembly decoder.** The page's decoding is the browser's hardware decoder (WebCodecs). A decoder in WebAssembly would run in software, slower and with more CPU. The page's own JavaScript costs 2–5 ms a frame. The time goes to the link, the decoder's buffering and the device.
- **Software decoding in WebKit** (`hardwareAcceleration: "prefer-software"`): the decoder held the same frames.

## How to measure

| Tool | What it tells | How |
|---|---|---|
| **Stats** (⌥I in the viewer) | p50 / p95 of every stage, for this page | [mcp.md](mcp.md#where-the-time-goes) |
| `viewer pipeline` log lines | The same numbers for every viewer, every 30 s | `grep "viewer pipeline" /usr/local/var/log/seiji.log` |
| Viewer trace | Every frame, input and helper line, with times | `PUT /v1/admin/viewer {"trace": true}`, then `GET /v1/admin/viewer/trace` ([mcp.md](mcp.md#the-viewer-trace)) |
| Viewer diagnosis | 40 s of scripted taps, keys and drags read back from a probe page: each input's stages, lost and wrong inputs, stalls, damaged frames | ⌃⌥D in a viewer with control, then **Run**; reports in `GET /v1/admin/viewer/diag` ([mcp.md](mcp.md#the-viewer-diagnosis)) |
| Session recording | A real session, as it happened: the video, every input with its stages and touch point, inputs the screen never answered, stalls, the app's log, as OpenTelemetry spans and a computed summary | `PUT /v1/admin/viewer {"record": true}` (or **Recording on** in the Tern plugin), then `GET /v1/admin/recordings` ([mcp.md](mcp.md#session-recordings)) |

To compare two builds, run the diagnosis twice in the same browser on the same host, and turn the trace on for the second run so the helper's lines explain what the numbers show. To find out why a real session went wrong (a frozen screen, a tap that did nothing), keep recordings on while people test: the slowest and unanswered inputs in the summary point to the second of the video to watch.
