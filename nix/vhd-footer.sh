# Prints the footer that makes a raw disk image of the given size a fixed VHD.
size=$1

hex() { printf "%0$1x" "$2"; }

# "conectix", features, version 1.0, no next header, no time, creator
before=636f6e6563746978$(hex 8 2)$(hex 8 0x10000)ffffffffffffffff$(hex 8 0)
before+=$(hex 8 0)$(hex 8 0xa0000)$(hex 8 0)
# Original and current size, no geometry, type "fixed"
before+=$(hex 16 "$size")$(hex 16 "$size")$(hex 8 0)$(hex 8 2)
# Always the same id, to get the same image from the same input
id=57534c6700004000800073797374656d

sum=0
for ((i = 0; i < ${#before}; i += 2)); do sum=$((sum + 0x${before:i:2})); done
for ((i = 0; i < ${#id}; i += 2)); do sum=$((sum + 0x${id:i:2})); done

footer=$before$(hex 8 $((~sum & 0xffffffff)))$id
printf "$(sed 's/../\\x&/g' <<< "$footer")"
head -c $((512 - ${#footer} / 2)) /dev/zero
