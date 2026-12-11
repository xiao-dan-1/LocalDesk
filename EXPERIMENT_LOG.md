# LocalDesk Optimization Experiment Log

Rule: One isolated change per commit → immediate offline release 1080p60 measurement (`--source synthetic --width 1920 --height 1080 --encoder auto --fps 60`) → 1 log row.

| # | Commit | Change (What) | Reason (Why) | 1080p60 Measured Result (`HEADLESS_OK`) |
| :--- | :--- | :--- | :--- | :--- |
| 0 | `22bce8e` | Baseline Milestone 1 (`h264_nvenc` `p1`, `YUV420P` via CPU `SwsContext`, `mpsc::channel(4)`, `8000 kbps`) | Establish clean 1920x1080@60fps baseline before any optimization | `fps=58.4` \| `enc 10.85/14.53ms` \| `net 0.20/0.58ms` \| `dec 3.58/6.62ms` \| `total 15.22/19.36ms` |
