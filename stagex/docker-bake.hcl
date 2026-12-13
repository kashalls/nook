# Tarn's own packages, built on StageX. Every stagex/* image comes from
# pins.hcl; packages name each other as tarn/<name>.
#   docker buildx bake -f stagex/docker-bake.hcl -f stagex/pins.hcl
group "default" {
  targets = ["libtirpc"]
}

target "libtirpc" {
  inherits = ["_stagex"]
  context  = "stagex/packages/libtirpc"
}
