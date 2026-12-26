# `nix run .#try`: runs the image until the next `wsl --shutdown`.
{
  writeShellScriptBin,
  runtimeShell,
  vhd,
}:
writeShellScriptBin "try" ''
  exec ${runtimeShell} ${../try.sh} ${vhd} "$@"
''
