# With minimizing, maximizing and moving for X11 applications that draw their own title
# bar, such as Chromium: https://github.com/Supreeeme/xwayland-satellite/pull/546
# The other patch is ours. Copying from X11 applications sometimes hung without it.
{ xwayland-satellite, xwayland-wslg }:
(xwayland-satellite.override { xwayland = xwayland-wslg; }).overrideAttrs (old: {
  patches = (old.patches or [ ]) ++ [
    ./xwayland-satellite-window-buttons.patch
    ./xwayland-satellite-queued-events.patch
  ];
})
