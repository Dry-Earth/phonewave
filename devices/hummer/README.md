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
| GPU (Adreno gen80000) | needs the stock `gen80000_*` firmware in the boot tail (not yet in the vault) |
| Wi-Fi (WCN7860 / ath12k) | needs the WCN7860 firmware (from the stock modem partition's `image/peach/` or vendor, not yet in the vault) |
| Bluetooth (WCN7860) | qca/gngbtfw20.mbn + qca/gngbtnv20.bin carried in `boot/tail/firmware/qca/` |
| Charging (SC8517) | not ported; the i2c hub QUP (geniqup@9c0000) is disabled in the DTS until its AHB clock is fixed |
| Audio, cameras, NFC, IR | not ported |

## Boot tail

`boot/tail/` is merged into the erofs tail after the kernel (`image/boot-tail`):

- `stock-firmware.conf` + `stock-firmware.sha256`: binds the ADSP/CDSP
  firmware from the booted slot's `modem` partition (`image/` folder) to
  `qcom/sm8750/oneplus/hummer`;
- `firmware/qca/gngbtfw20.mbn` and `firmware/qca/gngbtnv20.bin`: the WCN7860
  Bluetooth RAM patch (ELF) and NVM, extracted from the stock `bluetooth`
  partition (`image/brhbtfw20.mbn`, `image/brhbtnv20.bin`).

The GPU microcode/zap shader and the WCN7860 Wi-Fi set are not in the tail
yet: they live in the stock vendor partition and still need to be copied to
`boot/tail/firmware/` (or the vault's `firmware/tail/`).

## Build

`boot/build-boot.sh N` uses the linux-perpetua build tree, the device vault
(`device-vault/hummer/stock/boot_b-template.img` from the original ColorOS
`boot_b`, firmware/tail, boot output) and `image/boot-tail`.
