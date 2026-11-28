#!/bin/sh
# Install or uninstall the ezdisplay kiosk client on Nura / postmarketOS.
# Usage: sudo ./install.sh [--uninstall]
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

# The user the display client runs as (the main non-root user on the device)
KIOSK_USER="${SUDO_USER:-user}"

die() { echo "ERROR: $*" >&2; exit 1; }

if [ "$(id -u)" -ne 0 ]; then
	die "run as root: sudo $0 $*"
fi

# Detect init system
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
	INIT=systemd
elif command -v rc-update >/dev/null 2>&1; then
	INIT=openrc
else
	die "neither systemd nor OpenRC found"
fi
echo "Detected init system: $INIT"

# --- Uninstall ---
if [ "${1:-}" = "--uninstall" ]; then
	echo "Stopping services..."
	if [ "$INIT" = systemd ]; then
		systemctl stop ezd-kiosk 2>/dev/null || true
		systemctl disable ezd-kiosk 2>/dev/null || true
		rm -f /etc/systemd/system/ezd-kiosk.service
		systemctl daemon-reload
	else
		rc-service ezd-kiosk stop 2>/dev/null || true
		rc-update del ezd-kiosk default 2>/dev/null || true
		rm -f /etc/init.d/ezd-kiosk
	fi

	echo "Removing files..."
	rm -f /etc/conf.d/ezd-kiosk
	rm -f /usr/local/bin/ezd-kiosk-session
	rm -f /usr/local/bin/ezd-linux-client
	rm -f /var/log/ezd-kiosk.log
	echo "Uninstalled. System packages (cage, ffmpeg, etc.) were left in place."
	exit 0
fi

# --- Install ---
echo "Installing ezdisplay kiosk client..."

# Runtime dependencies
echo "Installing system packages..."
apk add --no-progress \
	cage wlr-randr seatd \
	mesa-dri-gallium mesa-egl \
	sdl2 \
	ffmpeg-libs \
	font-dejavu

# Build dependencies (needed to compile ezd-linux-client)
echo "Installing build dependencies..."
apk add --no-progress \
	cargo build-base clang pkgconf \
	sdl2-dev \
	ffmpeg-dev

# Build ezd-linux-client
EZD_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
echo "Building ezd-linux-client (this may take a while on device)..."
cd "$EZD_ROOT"
cargo build --release -p ezd-linux-client || die "build failed"

# Install the binary
install -m 755 "$EZD_ROOT/target/release/ezd-linux-client" /usr/local/bin/ezd-linux-client

# Install scripts and config (preserve existing config)
mkdir -p /etc/conf.d /usr/local/bin
install -m 755 "$SCRIPT_DIR/usr/local/bin/ezd-kiosk-session" /usr/local/bin/ezd-kiosk-session
if [ ! -f /etc/conf.d/ezd-kiosk ]; then
	install -m 644 "$SCRIPT_DIR/etc/conf.d/ezd-kiosk" /etc/conf.d/ezd-kiosk
else
	echo "Keeping existing /etc/conf.d/ezd-kiosk"
fi

# Set the kiosk user in config
sed -i "s/^EZD_USER=.*/EZD_USER=\"${KIOSK_USER}\"/" /etc/conf.d/ezd-kiosk

# System setup
echo "Configuring system..."
for grp in video input seat; do
	addgroup "$KIOSK_USER" "$grp" 2>/dev/null || true
done

# Install and enable service
if [ "$INIT" = systemd ]; then
	mkdir -p /etc/systemd/system
	install -m 644 "$SCRIPT_DIR/etc/systemd/system/ezd-kiosk.service" /etc/systemd/system/ezd-kiosk.service
	systemctl daemon-reload
	systemctl enable seatd 2>/dev/null || true
	systemctl start seatd 2>/dev/null || true
	# Disable getty on tty1 (free it for the compositor)
	systemctl disable getty@tty1 2>/dev/null || true
	systemctl stop getty@tty1 2>/dev/null || true
	systemctl enable ezd-kiosk
	START_CMD="sudo systemctl start ezd-kiosk"
	RESTART_CMD="sudo systemctl restart ezd-kiosk"
else
	mkdir -p /etc/init.d
	install -m 755 "$SCRIPT_DIR/etc/init.d/ezd-kiosk" /etc/init.d/ezd-kiosk
	rc-update add seatd default 2>/dev/null || true
	rc-service seatd start 2>/dev/null || true
	# Disable getty on tty1 (free it for the compositor)
	if [ -L /etc/init.d/agetty.tty1 ] || [ -f /etc/init.d/agetty.tty1 ]; then
		rc-update del agetty.tty1 default 2>/dev/null || true
	fi
	rc-update add ezd-kiosk default
	START_CMD="sudo rc-service ezd-kiosk start"
	RESTART_CMD="sudo rc-service ezd-kiosk restart"
fi

echo ""
echo "Installed. Edit /etc/conf.d/ezd-kiosk then:"
echo "  $START_CMD"
echo ""
echo "To connect, run on your PC:"
echo "  adb forward tcp:27183 tcp:27183"
echo "  ezd-host run"
