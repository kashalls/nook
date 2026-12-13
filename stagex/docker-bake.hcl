# Tarn's own packages, built on StageX. Every stagex/* image comes from
# pins.hcl; packages name each other as tarn/<name>.
#   docker buildx bake -f stagex/docker-bake.hcl -f stagex/pins.hcl
group "default" {
  targets = ["libtirpc", "lz4", "erofs-utils", "lvm2", "cryptsetup", "systemd"]
}

target "_package" {
  inherits   = ["_stagex"]
  dockerfile = "Containerfile"
}

target "libtirpc" {
  inherits = ["_package"]
  context  = "stagex/packages/libtirpc"
}

target "lz4" {
  inherits = ["_package"]
  context  = "stagex/packages/lz4"
}

target "erofs-utils" {
  inherits = ["_package"]
  context  = "stagex/packages/erofs-utils"
  contexts = {
    "tarn/lz4" = "target:lz4"
  }
}

target "lvm2" {
  inherits = ["_package"]
  context  = "stagex/packages/lvm2"
}

target "cryptsetup" {
  inherits = ["_package"]
  context  = "stagex/packages/cryptsetup"
  contexts = {
    "tarn/lvm2" = "target:lvm2"
  }
}

target "systemd" {
  inherits = ["_package"]
  context  = "stagex/packages/systemd"
  contexts = {
    "tarn/lvm2"       = "target:lvm2"
    "tarn/cryptsetup" = "target:cryptsetup"
  }
}
