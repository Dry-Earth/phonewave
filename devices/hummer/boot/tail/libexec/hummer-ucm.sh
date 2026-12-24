#!/bin/sh
# Install the OnePlus Ace 5 Pro ALSA UCM profile and WirePlumber rule from the
# boot tail mounted at /usr/lib/modules/<uname -r>/.
set -eu

for d in /usr/lib/modules/*/ucm2; do
	[ -d "$d" ] || continue
	mkdir -p /usr/share/alsa/ucm2
	cp -a "$d"/. /usr/share/alsa/ucm2/

	# alsa-lib looks the card up by the short name the ASoC driver exposes;
	# add a link and a conf.d alias for any other name the kernel reports
	# for the card (e.g. a sanitised id) so the profile is still found.
	for nf in /sys/class/sound/card*/name; do
		[ -f "$nf" ] || continue
		name=$(cat "$nf")
		[ -n "$name" ] || continue
		[ "$name" = "OnePlus Ace 5 Pro" ] && continue
		ln -sfn "OnePlus Ace 5 Pro" "/usr/share/alsa/ucm2/Qualcomm/sm8750/$name"
		sed -e "s#/Qualcomm/sm8750/OnePlus Ace 5 Pro/HiFi.conf#/Qualcomm/sm8750/$name/HiFi.conf#" \
			-e "s#/Qualcomm/sm8750/OnePlus Ace 5 Pro/VoiceCall.conf#/Qualcomm/sm8750/$name/VoiceCall.conf#" \
			"/usr/share/alsa/ucm2/conf.d/sm8750/OnePlus Ace 5 Pro.conf" \
			> "/usr/share/alsa/ucm2/conf.d/sm8750/$name.conf"
	done
done

for w in /usr/lib/modules/*/wireplumber; do
	[ -d "$w" ] || continue
	mkdir -p /usr/share/wireplumber/wireplumber.conf.d
	cp -a "$w"/. /usr/share/wireplumber/wireplumber.conf.d/
done

# Sensor profiles braun needs but the base image does not carry yet (IMX906).
for b in /usr/lib/modules/*/braun/sensors; do
	[ -d "$b" ] || continue
	mkdir -p /usr/share/braun/sensors
	cp -a "$b"/. /usr/share/braun/sensors/
done
