#!/bin/zsh
# Build the Ace 5 Pro's own build of linux-perpetua and its boot image: the
# kernel, then the filesystem image/boot-tail packs with its modules, the
# firmware that overrides linux-firmware's and tail/. The boot userspace is
# the init_boot image of image/init-boot; no device access.
# Usage: build-boot.sh N [--name NAME] [BUILD-OPTIONS...]
#   (release <version>-devicesN-hummer, built unless it exists; writes the
#   vault's boot/boot-NAME.img, NAME defaulting to N)
#
# The phone's stock boot_b (the ColorOS image, from the 408 partition backup)
# is the header/AVB template in the vault's stock/.
set -eu -o pipefail
N=${1:?number}
shift
NAME=$N
[[ ${1:-} == --name ]] && { NAME=${2:?name}; shift 2 }
P=${PERPETUA_BUILD:-/mnt/development/denial-os/linux-perpetua-build}
V=${PHONEWAVE_VAULT:-/mnt/development/denial-os/device-vault}/hummer
K=${PHONEWAVE_KERNEL:-/mnt/development/denial-os/linux-perpetua}
HERE=${0:A:h}
TEMPLATE=$V/stock/boot_b-template.img
OUT=$P/releases/devices-$N-hummer
[[ ! -e $V/boot/boot-$NAME.img ]] || { echo "boot-$NAME.img is already in the vault; take a new name" >&2; exit 1 }
(cd $V/stock && sha256sum -c --quiet SHA256SUMS)
[[ -e $OUT/manifest.json ]] || $P/tools/devices-build hummer $N "$@"
REL=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["release"])' $OUT/manifest.json)

T=$(mktemp -d)
trap 'rm -rf $T' EXIT
mkdir $T/device
cp -a $HERE/tail/. $T/device/
# The firmware that overrides linux-firmware's, laid out as the tail's
# firmware/ at the names the kernel asks for. These come from this phone's
# stock vendor partition (the vault's firmware/tail/ ORIGIN-mainline.txt):
# the GPU microcode and the board's zap shader (qcom/gen80000_*), and the
# WCN7860 Wi-Fi firmware (ath12k/WCN7860/hw2.0). The Bluetooth RAM patch and
# NVM (qca/gngbtnv20.bin, qca/gngbtfw20.mbn) come from the stock bluetooth
# partition and are carried in tail/firmware/. The ADSP and CDSP firmware is
# bound from the phone's own modem partition (tail/stock-firmware.conf).
(cd $V/firmware/tail && sha256sum -c --quiet SHA256SUMS)
mkdir $T/device/firmware
(cd $V/firmware/tail && find ath12k/WCN7860 qcom/gen80000_zap.mbn qcom/gen80000_sqe.fw \
	qcom/gen80000_gmu.bin qcom/gen80000_aqe.fw -type f -print0 | cpio -0 -pdm --quiet $T/device/firmware)
${HERE:h:h:h}/image/boot-tail $OUT $T/device $T/tail.erofs

mkdir -p $V/boot
cd $V/boot
[[ -e kernel-Image-$N ]] || cp $OUT/artifacts/Image kernel-Image-$N
cmp -s kernel-Image-$N $OUT/artifacts/Image || { echo "kernel-Image-$N differs from release $N" >&2; exit 1; }
$K/devices/boot/android-gki boot $TEMPLATE kernel-Image-$N boot-$NAME.img --tail $T/tail.erofs
sha256sum boot-$NAME.img >> SHA256SUMS
echo "built boot-$NAME.img ($REL)"
