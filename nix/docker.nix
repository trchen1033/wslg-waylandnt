# Docker, laid out like in other distributions. The package of nixpkgs wraps the
# programs such that they bring their own containerd, Git, Python and so on.
{
  runCommand,
  makeBinaryWrapper,
  docker_25,
  docker-buildx,
}:
let
  # The version that the containers of WSL are made for
  docker = docker_25;
  inherit (docker) moby;
in
runCommand "wslg-docker-${docker.version}" { nativeBuildInputs = [ makeBinaryWrapper ]; } ''
  install -Dm755 -t $out/bin ${moby}/libexec/docker/{dockerd,docker-proxy,docker-init}
  install -Dm755 -t $out/libexec/docker/cli-plugins ${docker-buildx}/libexec/docker/cli-plugins/docker-buildx
  # In nixpkgs, this variable replaces the usual folders.
  install -Dm755 -t $out/libexec/docker ${docker}/libexec/docker/docker
  makeWrapper $out/libexec/docker/docker $out/bin/docker \
    --set-default DOCKER_CLI_PLUGIN_DIRS $out/libexec/docker/cli-plugins
''
