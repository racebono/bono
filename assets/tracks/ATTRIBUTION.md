# Bono Track Catalog Attribution & Licensing

This directory contains Bono's bundled layout-centric track catalog (`manifest.json` and
`layouts/*.json`), built exclusively from commercially-compatible, clean-room sources. No data
from NonCommercial (`CC BY-NC-*`) or strong-copyleft (`GPL`/`AGPL`) datasets is included.

## Licensing

- **OpenStreetMap-derived layouts (`ODbL 1.0`):** Layout files whose `source` field cites
  OpenStreetMap are made available under the Open Database License (ODbL 1.0):
  https://opendatacommons.org/licenses/odbl/
- **All other catalog files (`MIT`):** `manifest.json`, this file, and all layout files not
  derived from OpenStreetMap are licensed under the MIT License (full text below).

## Sources

### 1. Bono Track Catalog Curation
- **License:** MIT License — Copyright (c) 2026 Alex Andreba
- **Scope:** Schema, simulator alias mappings, official FIA/ACO/IMSA/circuit turn numbers and
  names (factual data), straight names, and data sanitization.

### 2. CrewChiefV4 (`trackLandmarksData.json`, `iracing-track.json`, `lap_lengths.json`)
- **Upstream:** https://gitlab.com/mr_belowski/CrewChiefV4
- **License:** MIT License — Copyright (c) 2019-2024 Britton IT Ltd
- **Scope:** Normalized corner spans for iRacing, RaceRoom, and shared circuits, converted from
  metre-based landmark ranges and sanitized for display.

### 3. LMU-Telemetry-Lab (`track_corners.json`, `track_sectors.json`)
- **Upstream:** https://github.com/rabbit20031225/LMU-Telemetry-Lab
- **License:** MIT License — Copyright (c) 2026 LMU Telemetry Lab Contributors
- **Scope:** Corner spans, apexes, turn directions, and sector splits for Le Mans Ultimate layouts.

### 4. `bacinger/f1-circuits`
- **Upstream:** https://github.com/bacinger/f1-circuits
- **License:** MIT License — Copyright (c) 2019-2025 Tomislav Bacinger
- **Scope:** Circuit centerline outlines where used for curvature analysis.

### 5. RaceRoom Track & Layout Index (`r3e-data.json`)
- **Upstream:** https://github.com/kwstudios-sweden/r3e-spectator-overlay
- **License:** The Unlicense
- **Scope:** Mapping RaceRoom numeric layout IDs to RaceRoom's reported `"Track - Layout"` names.

### 6. OpenStreetMap Contributors
- **Upstream:** https://www.openstreetmap.org
- **License:** Open Database License (ODbL 1.0) — https://opendatacommons.org/licenses/odbl/
- **Scope:** Layouts whose `source` field cites OpenStreetMap derive their normalized turn
  positions, curvature directions/tightness scales, and pit-lane entry/exit fractions from
  OpenStreetMap circuit centerlines (`© OpenStreetMap contributors, ODbL`).

## MIT License Notice

Copyright (c) 2026 Alex Andreba
Copyright (c) 2019-2024 Britton IT Ltd (CrewChiefV4)
Copyright (c) 2026 LMU Telemetry Lab Contributors (LMU-Telemetry-Lab)
Copyright (c) 2019-2025 Tomislav Bacinger (bacinger/f1-circuits)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
