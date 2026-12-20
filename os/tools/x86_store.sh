# Sourced by the two x86 UEFI builders after the store has a standard library.
# Store files and output images that contain the maintenance key must remain private.
seed_x86_store() {
  local tool=$1 store=$2 os=$3 key=$4 probe=$5
  if [ -n "$key" ]; then
    [ -f "$key" ] && [ "$(wc -c < "$key")" -eq 32 ] || fail "--key-file requires a private file containing 32 raw random bytes"
    if cmp -s -n 32 "$key" /dev/zero; then fail "--key-file cannot contain all zeroes"; fi
    "$tool" disk put "$store" /sys/ota_key "$key" >/dev/null
  fi
  if [ "$probe" = 1 ]; then
    [ -n "$key" ] || fail "--driver-probe requires --key-file"
    local driver="$os/drivers/usb/usb_probe"
    "$tool" disk put "$store" /drivers/makepados_driver_api/src/lib.rs "$os/drivers/api/makepados_driver_api/src/lib.rs"
    "$tool" disk put "$store" /drivers/usb_probe/driver.toml "$driver/driver.toml"
    "$tool" disk put "$store" /drivers/usb_probe/src/lib.rs "$driver/src/lib.rs"
    printf kernel | "$tool" disk put "$store" /boot/display /dev/stdin
    "$tool" disk put "$store" /sys/live_drivers /dev/stdin <<<usb_probe
  fi
}
