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
| Wi-Fi (WCN7860 / ath12k) | not yet in the tail: needs `ath12k/WCN7860/hw2.0/*` mapped from the stock `firmware_mnt/image/peach/` (`amss20.bin`, `Data20.msc`, `bdwlan.eXX`) |
| Bluetooth (WCN7860) | qca/gngbtfw20.mbn + qca/gngbtnv20.bin carried in `boot/tail/firmware/qca/` |
| Charging (SC8517) | not ported; the i2c hub QUP (geniqup@9c0000) is disabled in the DTS until its AHB clock is fixed |
| Audio, cameras, NFC, IR | not ported |

## Boot tail

`boot/tail/` is merged into the erofs tail after the kernel (`image/boot-tail`):

- `stock-firmware.conf` + `stock-firmware.sha256`: binds the ADSP/CDSP
  firmware from the booted slot's `modem` partition (`image/` folder) to
  `qcom/sm8750/oneplus/hummer`;
- `firmware/qca/gngbtfw20.mbn` and `firmware/qca/gngbtnv20.bin`: the WCN7860
  Bluetooth RAM patch (ELF) and NVM, pulled from the stock `bluetooth`
  partition (`gngbtfw20.mbn`, `gngbtnv20.bin`);
- `firmware/qcom/gen80000_{aqe.fw,gmu.bin,sqe.fw,zap.mbn}`: the Adreno GPU
  firmware and zap shader from the stock vendor firmware (the zap shader
  sits outside `qcom/sm8750/oneplus/hummer/` because stock-firmware bind-mounts
  the modem firmware over that folder).

The WCN7860 Wi-Fi set is still missing from the tail.

## Build

`boot/build-boot.sh N` uses the linux-perpetua build tree, the device vault
(`device-vault/hummer/stock/boot_b-template.img` from the original ColorOS
`boot_b`, firmware/tail, boot output) and `image/boot-tail`.
