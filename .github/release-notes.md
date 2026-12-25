Choose the zip file for your computer: `arm64` for Windows on Arm, `x64` for all others.

1. Unpack it, for example to `C:\Users\<you>\wslg`.
2. In `C:\Users\<you>\.wslconfig`, name the image under `[wsl2]`:
   ```ini
   [wsl2]
   systemDistro=C:\\Users\\<you>\\wslg\\system_arm64.vhd
   ```
3. Run `wsl --shutdown`, and start your distribution again.

WSL uses this image to start **all** distributions. If none starts any more, remove that
line and run `wsl --shutdown` again.

**The x64 image is untested.** It is built the same way, but nobody has booted it yet.

You don't need the `sources` files to use this. They have the source code of the programs
in the image, as the licenses of many of them ask for.
