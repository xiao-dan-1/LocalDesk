# LocalDesk Optimization Experiment Log

Rule: One isolated change per commit → immediate offline release 1080p60 measurement (`--source synthetic --width 1920 --height 1080 --encoder auto --fps 60`) → 1 log row.

| # | Commit | Change (What) | Reason (Why) | 1080p60 Measured Result (`HEADLESS_OK`) |
| :--- | :--- | :--- | :--- | :--- |
| 0 | `22bce8e` | Baseline Milestone 1 (`h264_nvenc` `p1`, `YUV420P` via CPU `SwsContext`, `mpsc::channel(4)`, `8000 kbps`) | Establish clean 1920x1080@60fps baseline before any optimization | `fps=58.4` \| `enc 10.85/14.53ms` \| `net 0.20/0.58ms` \| `dec 3.58/6.62ms` \| `total 15.22/19.36ms` |
| 1 | `5f435ed` | Feed `AV_PIX_FMT_BGRA` directly into `h264_nvenc` (`rgb_mode=yuv420`) | Eliminate 1080p CPU `SwsContext` BGRA→YUV420P conversion per frame | `fps=60.4` \| `enc 6.60/8.01ms` \| `net 0.18/0.32ms` \| `dec 2.39/4.72ms` \| `total 9.24/11.85ms` |
| 2 | `11c6101` | Bound host send queue to 1 frame (`mpsc::channel(1)`), disable extra sleep for Wayland, drain PipeWire buffers in `process()` | Prevent post-encode queue buildup & stale compositor buffer lag | `fps=60.2` \| `enc 7.17/8.60ms` \| `net 0.19/0.34ms` \| `dec 2.75/4.96ms` \| `total 10.03/12.98ms` |
| 3 | `c21ac72` | Upgrade `h264_nvenc` `p1 → p4`, raise default bitrate to `12000 kbps`, add `--chroma 420\|444` (`YUV444P→BGRA32`) | Eliminate 4:2:0 color fringing & compression blur on small colored text | `4:2:0`: `fps=60.3`, `enc 8.32/10.20ms`, `total 11.65/16.32ms`; `4:4:4`: `fps=61.1`, `enc 8.12/11.59ms`, `dec 8.56/16.65ms`, `total 17.59/35.01ms` |
| 4 | `9644120` | Set `SDL_HINT_RENDER_SCALE_QUALITY=best` and add `1` key toggle (`Fit` ↔ `1:1` native pixels) | Fix nearest-neighbor 1px stroke loss when 1080p stream scales into 720p window | `4:4:4`: `fps=59.5`, `enc 9.61/11.59ms`, `dec 10.51/16.25ms`, `total 20.46/27.01ms`; visual check confirmed intact 1px strokes |
