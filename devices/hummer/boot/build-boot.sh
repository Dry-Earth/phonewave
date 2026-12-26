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
# The four per-camera calibrations and the stock vendor firmware/TA files are
# private data. They live in the private repository
# Dry-Earth/hummer-ace5pro-tuning (camera/toml/ and firmware/), never in this
# public tree. Set HUMMER_TUNING_DIR to an existing checkout, or let this
# clone the private repository with the caller's git credentials (or
# HUMMER_TUNING_REPO).
TUNING_DIR=${HUMMER_TUNING_DIR:-}
if [[ -z $TUNING_DIR ]]; then
  TUNING_REPO=${HUMMER_TUNING_REPO:-git@github.com:Dry-Earth/hummer-ace5pro-tuning.git}
  TUNING_DIR=$T/tuning
  git clone --depth 1 --quiet "$TUNING_REPO" "$TUNING_DIR"
fi
for part in camera/toml firmware; do
  [[ -d $TUNING_DIR/$part ]] || {
    echo "build-boot: $TUNING_DIR/$part not found (set HUMMER_TUNING_DIR or HUMMER_TUNING_REPO)" >&2
    exit 1
  }
done
mkdir -p $T/device/braun $T/device/firmware
cp -a "$TUNING_DIR"/camera/toml/*.toml $T/device/braun/
cp -a "$TUNING_DIR"/firmware/. $T/device/firmware/
# All the firmware the tail carries is in tail/firmware/ at the names the
# kernel asks for: the GPU microcode and the board's zap shader
# (qcom/gen80000_*), the WCN7860 Wi-Fi firmware (ath12k/WCN7860/hw2.0) and
# its Bluetooth RAM patch and NVM (qca/gng*), each mapped from this phone's
# stock partitions. The ADSP and CDSP firmware is bound from the phone's own
# modem partition (tail/stock-firmware.conf).
${HERE:h:h:h}/image/boot-tail $OUT $T/device $T/tail.erofs

mkdir -p $V/boot
cd $V/boot
[[ -e kernel-Image-$N ]] || cp $OUT/artifacts/Image kernel-Image-$N
cmp -s kernel-Image-$N $OUT/artifacts/Image || { echo "kernel-Image-$N differs from release $N" >&2; exit 1; }
$K/devices/boot/android-gki boot $TEMPLATE kernel-Image-$N boot-$NAME.img --tail $T/tail.erofs
sha256sum boot-$NAME.img >> SHA256SUMS
echo "built boot-$NAME.img ($REL)"
