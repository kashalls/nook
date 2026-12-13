# Tarn's own packages, built on StageX. Every stagex/* image comes from
# pins.hcl; packages name each other as tarn/<name>.
#   docker buildx bake -f stagex/docker-bake.hcl -f stagex/pins.hcl
# Path to the module-signing key, a PEM private key and its certificate.
variable "TARN_MODULE_KEY" {
  default = ""
}

group "default" {
  targets = ["libtirpc", "lz4", "erofs-utils", "lvm2", "popt", "cryptsetup", "systemd", "linux", "zfs"]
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

target "popt" {
  inherits = ["_package"]
  context  = "stagex/packages/popt"
}

target "cryptsetup" {
  inherits = ["_package"]
  context  = "stagex/packages/cryptsetup"
  contexts = {
    "tarn/lvm2" = "target:lvm2"
    "tarn/popt" = "target:popt"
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

target "linux" {
  inherits = ["_package"]
  context  = "stagex/packages/linux"
  secret   = ["id=module_key,src=${TARN_MODULE_KEY}"]
}

target "zfs" {
  inherits = ["_package"]
  context  = "stagex/packages/zfs"
  contexts = {
    "tarn/libtirpc" = "target:libtirpc"
    "tarn/systemd"  = "target:systemd"
  }
}
