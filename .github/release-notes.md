Choose the zip file for your computer: `arm64` for Windows on Arm, `x64` for all others.

To try it first, unpack it, and run `sh try.sh` in that folder in WSL. It closes all Linux
GUI applications, and `wsl --shutdown` returns to the WSLg that you had.

To install it:

1. Unpack it, for example to `C:\Users\<you>\wslg`.
2. In `C:\Users\<you>\.wslconfig`, name the image under `[wsl2]`:
   ```ini
   [wsl2]
   systemDistro=C:\\Users\\<you>\\wslg\\system_arm64.vhd
   ```
3. Run `wsl --shutdown`, and start your distribution again.

WSL uses this image to start **all** distributions. If none starts any more, remove that
line and run `wsl --shutdown` again.
