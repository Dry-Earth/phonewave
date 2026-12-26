# OnePlus Ace 5 Pro (hummer, PKR110)

SM8750 ("sun") phone, the same SoC as the Pad 3 (`erhai`). The kernel side
lives in `linux-perpetua` (`arch/arm64/boot/dts/qcom/sm8750-oneplus-hummer.dts`
and the `oneplus,hummer-aa590` panel driver).

## Status

| Capability | State |
|---|---|
| Kernel boot to userspace | works |
| Display (AA590, msm DRM + fbcon) | works |
| Touch (Synaptics S3910 on SPI4) | works |
| USB gadget (ECM + ACM) | works |
| UFS | works (all GPT partitions by PARTNAME) |
| ADSP/CDSP firmware | bound from the stock `modem` partition (stock-firmware.conf) |
| GPU (Adreno gen80000) | carried in `boot/tail/firmware/qcom/` (`gen80000_{sqe.fw,gmu.bin,aqe.fw,zap.mbn}`, from the stock vendor firmware) |
| Wi-Fi (WCN7860 / ath12k) | firmware mapped from the stock `firmware_mnt/image/peach/` into `boot/tail/firmware/ath12k/WCN7860/hw2.0/`; PCIe0 enabled in the DTS, brought up with the ADSP/CDSP batch |
| Bluetooth (WCN7860) | qca/gngbtfw20.mbn + qca/gngbtnv20.bin carried in `boot/tail/firmware/qca/` |
| Haptics (PMIH0108 HAP530 LRA) | `qcom,spmi-haptics` node added in the DTS (`CONFIG_INPUT_QCOM_SPMI_HAPTICS=y`), pending test |
| Charging (SC8517) | not ported; the i2c hub QUP (geniqup@9c0000) is disabled in the DTS until its AHB clock is fixed |
| Audio, cameras, NFC | not ported (ADSP/CDSP remoteprocs enabled in the DTS) |
| IR blaster | `spi5` + `ir-spi-led` added in the DTS (`CONFIG_IR_SPI=y`), pending test |

## Boot tail

`boot/tail/` is merged into the erofs tail after the kernel (`image/boot-tail`).
Vendor firmware/TA binaries (`firmware/`) and hummer camera calibrations
(`braun/*.toml`) are private and injected into the tail at build time from
`Dry-Earth/hummer-ace5pro-tuning` (see Build below); they are not in this
public tree.

- `stock-firmware.conf` + `stock-firmware.sha256`: binds the ADSP/CDSP
  firmware from the booted slot's `modem` partition (`image/` folder) to
  `qcom/sm8750/oneplus/hummer`;
- `firmware/qca/gngbtfw20.mbn` and `firmware/qca/gngbtnv20.bin`: the WCN7860
  Bluetooth RAM patch (ELF) and NVM, pulled from the stock `bluetooth`
  partition (`gngbtfw20.mbn`, `gngbtnv20.bin`);
- `firmware/qcom/gen80000_{aqe.fw,gmu.bin,sqe.fw,zap.mbn}`: the Adreno GPU
  firmware and zap shader from the stock vendor firmware (the zap shader
  sits outside `qcom/sm8750/oneplus/hummer/` because stock-firmware bind-mounts
  the modem firmware over that folder);
- `firmware/ath12k/WCN7860/hw2.0/{amss.bin,aux_ucode.bin,m3.bin,qdss.cfg,regdb.bin,board.bin}`:
  the WCN7860 Wi-Fi firmware (ath12k), mapped from the stock vendor
  `firmware_mnt/image/peach/` (identical to the Pad 3's, same firmware
  release `WLAN.GNG.1.0-03342-...-1.81206.153`).
- `libexec/uff-jv-worker`: the native JIIOV worker for the stock C.15
  `uff_jv` TA (plain UFF framing, GPFS listener split with
  goodix-secure-storage, template mapping to `/var/lib/phonewave-fingerprint/secure-cache`).
  `hummer-fingerprint-overrides.service` installs it to
  `/usr/lib/phonewave-fingerprint/uff-jv-worker` before fprintd starts, so a
  `fingerprint-phonewave` package update cannot leave an old or missing worker.
- `libexec/goodix-secure-storage`: upstream goodix-secure-storage with
  `.github/workflows/hummer-legacy-gp.py` applied, serving the C.15 TA's
  legacy JIIOV `/mnt/vendor/persist/data/...` GPFS paths while keeping the
  upstream `/denial-fingerprint/uff/...` template handling. The
  `goodix-secure-storage.service` drop-in starts this copy from the tail
  directly.
- `denial/fingerprint.json`: hummer's sensor geometry and `panel_fd`
  illumination backend. The panel driver implements the stock local-HBM
  command, so no software `dim_layer` is needed.
- `systemd/system/fprintd.service.d/60-hummer-persist.conf`: lets the JIIOV
  file-service listener write calibration state back under
  `/run/persist/data` inside fprintd's sandbox.
- `libexec/dmail`, `libexec/dmailctl`: dmail built with the hummer VoLTE SMS
  over IMS fixes (phonewave `49a90c0`). `hummer-dmail-overrides.service`
  installs them to `/usr/bin` before dmail starts, so a package update cannot
  replace them with versions without those fixes.
- `systemd/system/dmail.service.d/20-hummer-reload.conf`: dmail has no
  SIGHUP handler; the encryption reload after PIN would kill it. Reload now
  sends SIGTERM and the unit restarts dmail with the message store open.
- `libexec/hummer-bt-autoconnect` + `hummer-bt-autoconnect.service`: BlueZ
  does not reconnect classic Bluetooth audio devices by itself. The service
  loops over paired audio devices and connects the ones that are not
  connected, so paired earbuds come back after rebooting the phone or
  powering the earbuds on.
- `libexec/hummer-modem-feature-map` + `hummer-modem-feature-map.service`:
  copies the `<Feature>` XML record from `oplusreserve1` into the kernel's
  `/sys/devices/platform/project-info/feature_map` before dmail starts the
  modem. The SM8750 modem needs this record, together with rmtfs's OnePlus
  board block, to report its IMEIs.

## Wi-Fi

The WCN7860 (PCI 17cb:110e) on PCIe0 runs on ath12k, which asks for
`ath12k/WCN7860/hw2.0/{amss,aux_ucode,m3,regdb,board}.bin` and `qdss.cfg`.
The tail carries the stock `peach/` files under those names:

| Stock file | Installed as |
| --- | --- |
| `amss20.bin` | `amss.bin` |
| `aux_ucode20.elf` | `aux_ucode.bin` |
| `phy_ucode20.elf` | `m3.bin` |
| `qdss_trace_config_v2.cfg` | `qdss.cfg` |
| `regdb.bin` | `regdb.bin` |
| `bdwlan.elf` | `board.bin` |

`Data20.msc` is the stock CNSS WLAN configuration and is not requested by
the mainline driver; `bdwlan.eXX` are per-board variants of the reference
`bdwlan.elf`.

## Build

`boot/build-boot.sh N` uses the linux-perpetua build tree, the device vault
(`device-vault/hummer/stock/boot_b-template.img` from the original ColorOS
`boot_b`, firmware/tail, boot output) and `image/boot-tail`.

The four per-camera calibration files (`imx906.toml`, `imx355.toml`,
`ov02b10.toml`, `imx471.toml`) and the stock vendor firmware/TA files
(`firmware/jiiov/`, `firmware/ath12k/`, `firmware/qca/`,
`firmware/qcom/`, `firmware/sipa.bin`) contain stock-derived private data and
are not stored in this public repository. They live in the private
`Dry-Earth/hummer-ace5pro-tuning` repository under `camera/toml/` and
`firmware/` and are injected into the boot tail at build time:
`build-boot.sh` uses `HUMMER_TUNING_DIR` when set, otherwise shallow-clones
the private repository from `HUMMER_TUNING_REPO` (default
`git@github.com:Dry-Earth/hummer-ace5pro-tuning.git`) using the caller's git
credentials.

The `.github/workflows/hummer.yml` workflow of the linux-perpetua fork also
packs the tail into the `linux-perpetua-hummer-<sha>` artifact
(`release/tail.erofs`): it checks out this repository's `hummer` branch, adds
the calibrations and firmware from the private tuning repository (using the
`HUMMER_TUNING_TOKEN` Actions secret), and runs
`phonewave/image/boot-tail release/devices-1-hummer
phonewave/devices/hummer/boot/tail release/tail.erofs`.
Locally, pack the boot image from the artifact's `Image` and `tail.erofs`
with the stock template:

```sh
node pack-boot.mjs boot boot_b-template.img release/devices-1-hummer/artifacts/Image \
  boot-hummer.img --tail release/tail.erofs
```
