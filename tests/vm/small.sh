# For the small virtual machines, to be read by a test: fills $lab/root with whittle and the
# tools that are named, and with zram's module. Run `pack` once the rest is there.
# Needs $lab, and $modules for the kernel's own folder.
fill_root() {
    mkdir -p "$lab"/root/{bin,proc,sys,dev,tmp,modules,data}
    local name lib tool module out order=0 line tools=(target/release/whittle)
    for name in "$@"; do tools+=("$(PATH=/usr/bin:/usr/sbin:/bin:/sbin command -v "$name")"); done
    for tool in "${tools[@]}"; do cp -L "$tool" "$lab/root/bin/$(basename "$tool")"; done
    ldd "${tools[@]}" | grep -o '/[^ ]*\.so[^ ]*' | sort -u |
        while read -r lib; do install -D "$lib" "$lab/root$lib"; done
    line=$(grep '/zram\.ko' "$modules/modules.dep")
    # What it depends on goes first.
    for module in $(echo "${line#*:}" | tr ' ' '\n' | tac) "${line%%:*}"; do
        order=$((order + 1))
        out=$lab/root/modules/$order.ko
        case $module in
            *.zst) zstd -dqo "$out" "$modules/$module" ;;
            *.xz) xz -dc "$modules/$module" >"$out" ;;
            *.gz) gzip -dc "$modules/$module" >"$out" ;;
            *) cp "$modules/$module" "$out" ;;
        esac
    done
}
pack() { (cd "$lab/root" && find . | cpio --quiet -o -H newc) >"$lab/initramfs"; }
