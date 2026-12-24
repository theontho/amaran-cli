# Known Bugs & Backend Caveats

### Amaran Desktop backend (`--backend desktop`)

Some commands listed in the vendor WebSocket API spec are not implemented or behave inconsistently in Amaran Desktop:

- `get_hsi` returns an unknown command error on tested Desktop versions (even though `set_hsi` works on the 150c).
- `get_protocol_versions` has returned errors on some Desktop versions.
- `desktop firmware update` is Desktop-only and has not been hardware-validated; no update-availability check is exposed.
- On the Desktop backend, the following commands have had limited live hardware testing (all of these are independently verified on the default direct-BLE backend):
  - `fan` (direct BLE Smart/Medium control and telemetry are verified — see [cooling safety](DIRECT_BLE.md#cooling-safety))
  - `group`
  - `color` (Desktop expects vendor color names; direct BLE converts named/hex colors to HSI)
  - `preset`
  - `quickshot`
  - `scene`
  - `toggle`

### RGB & advanced features

None of the tested fixtures advertise native RGB/XY or advanced HSI CCT/G/M modes, so those paths are not hardware-validated.

```text
Capabilities for 150c back (AAAA-BBBBB):

Lighting Support:
  Correlated Color Temperature (CCT): Yes (2500K - 7500K)
  Hue, Saturation, Intensity (HSI):   Yes
  Red, Green, Blue (RGB):             No
  Green-Magenta (GM):                 Yes (0 - 20)

Advanced Features:
  CCT Extension:      No
  Advanced HSI:       No
  GM v2 Support:      No
```

### Desktop on/off state desync

On the Desktop backend, after running `off` followed by `schedule simulate`, Amaran Desktop occasionally reported lights as off while one fixture was still on. Use the direct BLE backend (default) for authenticated state readback directly from the fixtures.
