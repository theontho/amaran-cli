# Amaran photometrics reference

Published illuminance at **1 m, in lux**, for amaran fixtures and their
accessories. Only figures printed by the manufacturer are listed. Nothing is
interpolated.

Only the four supported fixtures (200x, 200x S, 150c, Ray 120c) can be given
a curve: `maxLuxByModel` accepts only their keys, and an unknown key makes the
config fail to load. Tables for other models are reference material until
those fixtures are supported.

- **Bare** means no accessory ("No Accessories", "bare bulb", "naked"). The
  built-in curves (`DEFAULT_MAX_LUX_BY_MODEL` in `src/config.ts` and
  `default_lux_by_model` in `rust/crates/amaran-ble/src/dashboard.rs`) use the
  bare figures, so different fixtures are compared on the same basis.
- With a modifier, use that accessory's column at each Kelvin value. The
  ratio to bare varies with CCT: the Ray 120c's included Octa Dome 30 gives
  about 41% of bare at 2300K but about 36% at 5600K.
- Sources are the amaran help center
  (`help.amarancreators.com`, mirrored on `help.aputure.com`), product pages
  and official user manuals, checked on 2026-12-07. Older models whose pages
  are gone use Aputure documents hosted by retailers; those are marked.
- The built-in 150c curve also has calibrated points outside the 150c's
  native 2500–7500K range, for simulated colour temperatures. Those points are
  this project's own calibration, not manufacturer figures.

For example, to estimate a Ray 120c fitted with its Octa Dome 30 softbox, add
this property to the top-level object in `config.json` (it replaces the
built-in bare curve for that model):

```json
"maxLuxByModel": {
  "ray-120c": { "2300": 1968, "3200": 2497, "4300": 2470, "5600": 2378, "6500": 2326, "10000": 2128 }
}
```

## Supported fixtures

### 200x S (COB, 2700–6500K)

Beam: bare 111°, Hyper Reflector 26°.
[Help center](https://help.amarancreators.com/en/amaran-100xs-200xs/technical-specifications-photometrics)

| CCT | Bare | Hyper Reflector |
| --- | --- | --- |
| 2700K | 4930 | 35000 |
| 3200K | 5630 | 40200 |
| 4300K | 5980 | 42600 |
| 5600K | 6400 | 45400 |
| 6500K | 6060 | 42900 |

### 200x, original (COB, 2700–6500K)

Beam: bare 105°, 55° Hyper-Reflector 55°. Retailer-hosted Aputure one-sheet:
[foto.no](https://www.foto.no/media/multicase/documents/amaran/amaran%20200x%20spesifikasjoner.pdf)

| CCT | Bare | 55° Hyper-Reflector |
| --- | --- | --- |
| 2700K | 4650 | 34600 |
| 3200K | 5650 | 42300 |
| 4300K | 5670 | 43100 |
| 5600K | 6700 | 51600 |
| 6500K | 5950 | 46800 |

### 150c (2500–7500K)

[Help center](https://help.amarancreators.com/en/amaran-150c-300c/photometrics-technical-specifications).
The help center labels the first row 2300K, but the fixture's range starts
at 2500K and other Aputure documents say 2500K. The beam angle row on that
page is misaligned (bare 86° and Hyper Reflector 63° are the likely values).

| CCT | Bare | Hyper Reflector | Fresnel 2X Flood | Fresnel 2X Spot | Spotlight SE 19° | Spotlight SE 36° |
| --- | --- | --- | --- | --- | --- | --- |
| 2500K | 4160 | 12380 | 13020 | 26340 | 18740 | 6150 |
| 3200K | 4610 | 13680 | 14420 | 29120 | 20470 | 6680 |
| 4300K | 5120 | 15110 | 15960 | 32300 | 22160 | 7210 |
| 5600K | 5300 | 15610 | 16580 | 33500 | 22330 | 7260 |
| 7500K | 5600 | 16510 | 17490 | 35300 | 23910 | 7760 |

Spotlight SE figures are from its
[manual](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/Spotlight_SE-English20240424.pdf).
The built-in 150c curve extends below and above the native range with
calibrated values for simulated colour temperatures (1000–20000K).

### Ray 120c (2300–10000K; CCT+ mode 1800–20000K)

No beam angle published.
[User manual](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/amaranRay120c_UserManual_EN_20251201.pdf), p. 20.
The Octa Dome 30 is the included softbox.

| CCT | Bare | Octa Dome 30 | Mini Reflector | Mini Fresnel Spot 15° | Mini Fresnel Flood 30° |
| --- | --- | --- | --- | --- | --- |
| 2300K | 4770 | 1968 | 24500 | 29900 | 11540 |
| 3200K | 6850 | 2497 | 35600 | 43100 | 16620 |
| 4300K | 6770 | 2470 | 35400 | 42600 | 16480 |
| 5600K | 6520 | 2378 | 34000 | 41100 | 15840 |
| 6500K | 6370 | 2326 | 33300 | 40200 | 15520 |
| 10000K | 5830 | 2128 | 30500 | 36800 | 14190 |

## Other COB fixtures

### 100x S (2700–6500K)

Beam: bare 110°, Hyper Reflector 18°. Same help center page as the 200x S.

| CCT | Bare | Hyper Reflector |
| --- | --- | --- |
| 2700K | 2760 | 22470 |
| 3200K | 3410 | 28180 |
| 4300K | 3590 | 29670 |
| 5600K | 3640 | 30500 |
| 6500K | 3170 | 26080 |

### 200d S and 100d S (5600K)

[Help center](https://help.amarancreators.com/en/amaran-100ds-200ds/photometrics-technical-specifications)

| Model | Bare | Hyper Reflector | Beam (bare / reflector) |
| --- | --- | --- | --- |
| 200d S | 7890 | 55800 | 111° / 26° |
| 100d S | 4060 | 34600 | 111° / 17° |

### COB 60x S (2700–6500K) and COB 60d S (5600K)

Beam: bare 109° (60d S: 108°), Hyper Reflector (Mini) 14°.
[60x S](https://help.amarancreators.com/en/amaran-60xs/photometrics-technical-specifications),
[60d S](https://help.amarancreators.com/en/amaran-60ds/photometrics-technical-specifications)

| CCT | 60x S bare | 60x S Hyper Reflector (Mini) | 60d S bare | 60d S Hyper Reflector (Mini) |
| --- | --- | --- | --- | --- |
| 2700K | 2087 | 27750 | – | – |
| 3200K | 2100 | 28160 | – | – |
| 4300K | 2248 | 30500 | – | – |
| 5600K | 2427 | 33300 | 2940 | 37800 |
| 6500K | 2545 | 35100 | – | – |

### 300c (2500–7500K)

Beam: bare 90°, Hyper Reflector 65°. Same help center page as the 150c.

| CCT | Bare | Hyper Reflector | Fresnel 2X Flood | Fresnel 2X Spot | Spotlight SE 19° | Spotlight SE 36° |
| --- | --- | --- | --- | --- | --- | --- |
| 2500K | 7000 | 19790 | 18960 | 32800 | 21750 | 7390 |
| 3200K | 7520 | 21390 | 20440 | 35300 | 23940 | 8110 |
| 4300K | 8260 | 23510 | 22300 | 38600 | 26540 | 8980 |
| 5600K | 9370 | 26580 | 25120 | 43600 | 28560 | 9620 |
| 7500K | 9180 | 26200 | 24750 | 43000 | 27230 | 9140 |

### Original 100x, 100d, 200d, COB 60x, COB 60d

Aputure documents hosted by retailers:
[100x one-sheet (Teltec)](https://teltec.de/media/pdf/2e/g0/0d/Amaran-100x_One-Sheet_2020-12-08f.pdf),
[100d manual (Adorama)](https://www.adorama.com/col/productManuals/APAMARAN100D.pdf),
[200d one-sheet (foto.no)](https://www.foto.no/media/multicase/documents/amaran/amaran%20200d%20spesifikasjoner.pdf),
[COB 60x manual (foto.no)](https://www.foto.no/media/multicase/documents/amaran/amaran%20cob%2060x%20manual.pdf),
[COB 60d manual (foto.no)](https://www.foto.no/media/multicase/documents/amaran/amaran%20cob%2060d%20manual.pdf).

| CCT | 100x bare | 100x 55° Hyper-Reflector | COB 60x bare | COB 60x Hyper-Reflector |
| --- | --- | --- | --- | --- |
| 2700K | 2470 | 22500 | 2155 | 30800 |
| 3200K | 3000 | 27850 | 2126 | 30950 |
| 4300K | 3510 | 32100 | 2241 | 33250 |
| 5600K | 3700 | 34300 | 2374 | 35700 |
| 6500K | 3300 | 31100 | 2508 | 37775 |

100d at 5500K: bare 4300, 55° Hyper-Reflector 39500. 200d at 5600K: bare
8200, 55° Hyper-Reflector 65000. COB 60d at 5600K: bare 3310, Hyper-Reflector
45100.

## Ray series (2300–10000K; CCT+ mode 1800–20000K)

The sizes are 60c, 120c (above), 360c and 660c. No beam angles are published.
Manuals:
[60c](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/amaranRay60c_UserManual_EN_20251201.pdf),
[360c](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/amaranRay360c_UserManual_EN_20251201.pdf),
[660c](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/amaranRay660c_UserManual_EN_20251201.pdf).

### Ray 60c

| CCT | Bare | Octa Dome 30 | Mini Reflector | Mini Fresnel Spot 15° | Mini Fresnel Flood 30° |
| --- | --- | --- | --- | --- | --- |
| 2300K | 3260 | 1129 | 16310 | 20030 | 7740 |
| 3200K | 3810 | 1324 | 19130 | 23430 | 9090 |
| 4300K | 3910 | 1347 | 19530 | 23790 | 9250 |
| 5600K | 3760 | 1303 | 18830 | 23100 | 8940 |
| 6500K | 3690 | 1281 | 18500 | 22640 | 8780 |
| 10000K | 3430 | 1185 | 17220 | 20980 | 8150 |

### Ray 360c and Ray 660c

The included modifier is the amaran Reflector. Fresnel figures are published
only at 3 m and 5 m.

| CCT | 360c bare | 360c Octa Dome 90 | 360c Reflector | 660c bare | 660c Octa Dome 90 | 660c Reflector |
| --- | --- | --- | --- | --- | --- | --- |
| 2300K | 10050 | 8140 | 26400 | 24640 | 16650 | 58800 |
| 3200K | 15900 | 12900 | 41800 | 36300 | 24620 | 86900 |
| 4300K | 17130 | 13900 | 45000 | 38500 | 26060 | 91600 |
| 5600K | 17040 | 13790 | 44600 | 37900 | 25700 | 90400 |
| 6500K | 16680 | 13450 | 43400 | 37400 | 25210 | 88900 |
| 10000K | 15740 | 12700 | 41000 | 35600 | 24080 | 84400 |

## Halo series (2700–6500K, beam 85°)

[Halo 200x/300x/600x](https://help.amarancreators.com/en/amaran-halo-200x-300x-600x/specifications),
[Halo 60x/100x](https://help.amarancreators.com/en/amaran-halo-60x-100x/specifications).

Bare and the included dome (Light Dome 90 for 200x/300x/600x, Light Dome 60
for 60x/100x):

| CCT | 60x bare / dome | 100x bare / dome | 200x bare / dome | 300x bare / dome | 600x bare / dome |
| --- | --- | --- | --- | --- | --- |
| 2700K | 2570 / 1760 | 3670 / 2417 | 7800 / 7090 | 11850 / 11530 | 23600 / 21590 |
| 3200K | 2800 / 1927 | 4360 / 2892 | 9460 / 8620 | 14600 / 14250 | 27920 / 25590 |
| 4300K | 3070 / 2129 | 4890 / 3280 | 10500 / 9620 | 16200 / 15850 | 32000 / 29700 |
| 5600K | 3240 / 2255 | 4860 / 3290 | 10530 / 9670 | 16120 / 15890 | 32500 / 30300 |
| 6500K | 3270 / 2285 | 4630 / 3140 | 9800 / 9010 | 14360 / 14140 | 31200 / 29300 |

Reflector and Fresnel figures (Reflector / Fresnel Spot 15° / Fresnel Flood
45°; for 60x/100x: Mini Reflector / Mini Fresnel Spot 15° / Mini Fresnel
Flood 30°):

| CCT | 60x | 100x | 200x | 300x | 600x |
| --- | --- | --- | --- | --- | --- |
| 2700K | 21440 / 22500 / 7270 | 27910 / 28600 / 10010 | 22000 / 69800 / 12500 | 38100 / 108900 / 20290 | 72500 / 184300 / 38200 |
| 3200K | 23530 / 24510 / 7930 | 33500 / 34300 / 12020 | 26730 / 84900 / 15210 | 47200 / 135100 / 25060 | 86400 / 219600 / 45200 |
| 4300K | 26000 / 26980 / 8690 | 38100 / 39000 / 13690 | 29800 / 94800 / 17000 | 52600 / 151100 / 27920 | 99900 / 253800 / 51800 |
| 5600K | 27520 / 28470 / 9140 | 38400 / 39200 / 13790 | 29980 / 95600 / 17120 | 52600 / 151300 / 27870 | 102100 / 259100 / 52700 |
| 6500K | 27890 / 28770 / 6220 | 36700 / 37500 / 13210 | 27930 / 89100 / 15970 | 46800 / 134700 / 24780 | 98400 / 249400 / 50600 |

The Halo 60x Flood figure at 6500K (6220) breaks the trend and is probably a
typo on the source page.

## Panels and mats

### P60c (2500–7500K) and P60x (3200–6500K), beam 45°, bare

[Help center](https://help.amarancreators.com/en/amaran-p60c-p60x/photometrics-and-technical-specifications)

| CCT | P60c | P60x |
| --- | --- | --- |
| 2500K | 5000 | – |
| 3200K | 5200 | 4860 |
| 4300K | 5600 | 4940 |
| 5600K | 5900 | 5070 |
| 6500K | – | 5180 |
| 7500K | 6300 | – |

### Pano 60c and Pano 120c (2300–10000K, beam 45°)

[Pano 60c](https://help.amarancreators.com/en/amaran-pano-60c/specifications),
[Pano 120c](https://help.amarancreators.com/en/amaran-pano-120c/specifications).
Bare / Softbox / Light Control Grid / Diffuser:

| CCT | Pano 60c | Pano 120c |
| --- | --- | --- |
| 2300K | 5460 / 1435 / 1306 / 1237 | 10880 / 2950 / 2335 / 2700 |
| 3200K | 5800 / 1528 / 1396 / 1323 | 11870 / 3240 / 2558 / 2910 |
| 4300K | 5990 / 1580 / 1443 / 1363 | 12630 / 3450 / 2710 / 3080 |
| 5600K | 6290 / 1642 / 1501 / 1416 | 13260 / 3620 / 2835 / 3220 |
| 6500K | 6260 / 1680 / 1538 / 1449 | 13490 / 3680 / 2880 / 3260 |
| 10000K | 5800 / 1564 / 1438 / 1357 | 12920 / 3530 / 2770 / 3130 |

### Flexible mats F21c, F21x, F22x (2500–7500K)

[Help center](https://help.amarancreators.com/en/amaran-flexible-lights/photometrics-and-technical-specifications).
Bare / Softbox (1/2 stop). The help center prints the F22c table identical to
the F21c's, although the F22c is twice the power, so it is omitted here.

| CCT | F21c | F21x | F22x |
| --- | --- | --- | --- |
| 2500K | 2770 / 1680 | 3130 / 1678 | 5710 / 3750 |
| 3200K | 2890 / 1754 | 3208 / 1833 | 6050 / 3940 |
| 4300K | 3060 / 1860 | 3456 / 1873 | 6500 / 4210 |
| 5600K | 3360 / 2048 | 3632 / 1944 | 6960 / 4510 |
| 6500K | 3560 / 2182 | 3670 / 2116 | 7200 / 4690 |
| 7500K | 3460 / 2120 | 3960 / 2216 | 7510 / 4860 |

## Small and specialty lights

### Ace 25c (2300–10000K) and Ace 25x (2700–6500K), bare

[Ace 25c](https://help.amarancreators.com/en/amaran-ace-25c/photometrics-technical-specifications),
[Ace 25x](https://help.amarancreators.com/en/amaran-ace-25x/photometrics-technical-specifications).
Standard / Boost output. The Ace 25c Standard 5600K figure is printed as 1440
lux beside 106 fc (about 1140 lux), so one of the two is a typo.

| CCT | 25c Standard | 25c Boost | 25x Standard | 25x Boost |
| --- | --- | --- | --- | --- |
| 2300K | 936 | 1034 | – | – |
| 2700K | – | – | 1227 | 1301 |
| 3200K | 1053 | 1077 | 1254 | 1526 |
| 4300K | 1163 | 1500 | 1287 | 1563 |
| 5600K | 1440 | 1171 | 1346 | 1636 |
| 6500K | 1107 | 1136 | 1379 | 1544 |
| 10000K | 968 | 990 | – | – |

### Verge and Verge Max (2700–6500K)

[Verge](https://help.amarancreators.com/en/amaran-verge/specifications),
[Verge Max](https://help.amarancreators.com/en/amaran-verge-max/specifications)

| CCT | Verge bare | Verge Max bare | Verge Max Light Control Grid |
| --- | --- | --- | --- |
| 2700K | 683 | 1413 | 1043 |
| 3200K | 756 | 1806 | 1340 |
| 4300K | 830 | 2062 | 1532 |
| 5600K | 822 | 1955 | 1450 |
| 6500K | 797 | 1707 | 1266 |

### Tubes, bare

[Pixel Tubes](https://help.amarancreators.com/en/amaran-pixel-tubes/photometrics-technical-specifications-amaran-pixel-tube)
(2700–10000K, beam 180°);
[T2c manual](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/T2C-Manual-EN_220316.pdf),
[T4c manual](https://cdn.shopify.com/s/files/1/0862/5432/1947/files/T4C-Manual-EN_220316.pdf)
(2500–7500K). The PT2c's 10000K figure is printed as 83, the same as the
PT1c's, and is probably a typo.

| CCT | PT1c | PT2c | PT4c | T2c | T4c |
| --- | --- | --- | --- | --- | --- |
| 2500K | – | – | – | 421 | 676 |
| 2700K | 87 | 180 | 303 | – | – |
| 3200K | 88 | 181 | 306 | 443 | 690 |
| 4300K | 91 | 185 | 316 | 468 | 715 |
| 5600K | 95 | 195 | 332 | 475 | 744 |
| 6500K | 94 | 194 | 330 | 467 | 768 |
| 7500K | 89 | 185 | 322 | 479 | 785 |
| 10000K | 83 | 83 | 297 | – | – |

## Not covered

- amaran Go: only 0.5 m figures are published.
- F22c (see above), and accessories such as the Spotlight SE on their own: no
  usable 1 m figures.
