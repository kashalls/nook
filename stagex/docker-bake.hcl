# Tarn's own packages, built on StageX. Every stagex/* image comes from
# pins.hcl; packages name each other as tarn/<name>.
#   docker buildx bake -f stagex/docker-bake.hcl -f stagex/pins.hcl
# Path to the module-signing key, a PEM private key and its certificate.
variable "TARN_MODULE_KEY" {
  default = ""
}

variable "TARN_COMMIT" {
  default = ""
}

variable "IMAGE_VERSION" {
  default = "0.0.0"
}

# The image signing key and certificate (PEM).
variable "TARN_IMAGE_KEY" {
  default = ""
}

variable "TARN_IMAGE_CERT" {
  default = ""
}

group "default" {
  targets = ["libtirpc", "lz4", "erofs-utils", "lvm2", "popt", "cryptsetup", "systemd", "linux", "zfs", "libnl", "rpcbind", "nfs-utils", "smartmontools", "crun"]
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

target "libnl" {
  inherits = ["_package"]
  context  = "stagex/packages/libnl"
}

target "rpcbind" {
  inherits = ["_package"]
  context  = "stagex/packages/rpcbind"
  contexts = {
    "tarn/libtirpc" = "target:libtirpc"
    "tarn/systemd"  = "target:systemd"
  }
}

target "nfs-utils" {
  inherits = ["_package"]
  context  = "stagex/packages/nfs-utils"
  contexts = {
    "tarn/libnl"    = "target:libnl"
    "tarn/libtirpc" = "target:libtirpc"
    "tarn/systemd"  = "target:systemd"
  }
}

target "smartmontools" {
  inherits = ["_package"]
  context  = "stagex/packages/smartmontools"
}

target "crun" {
  inherits = ["_package"]
  context  = "stagex/packages/crun"
}

target "gnutls" {
  inherits = ["_package"]
  context  = "stagex/packages/gnutls"
}

target "samba" {
  inherits = ["_package"]
  context  = "stagex/packages/samba"
  contexts = {
    "tarn/gnutls" = "target:gnutls"
  }
}

# The container image of the SMB workload, not part of the OS.
target "samba-image" {
  inherits = ["_package"]
  context  = "stagex/workloads/samba"
  contexts = {
    "tarn/gnutls" = "target:gnutls"
    "tarn/samba"  = "target:samba"
  }
  tags = ["tarn/samba"]
}

target "binaries" {
  context    = "."
  dockerfile = "stagex/tarn.Containerfile"
  args = {
    TARN_COMMIT = TARN_COMMIT
  }
}

# Run image/stage.sh first: it fills image/extra.
target "image" {
  inherits = ["_package"]
  context  = "stagex/image"
  args = {
    IMAGE_VERSION = IMAGE_VERSION
  }
  contexts = {
    "extra"           = "image/extra"
    "repart"          = "image/repart"
    "tarn/lvm2"       = "target:lvm2"
    "tarn/popt"       = "target:popt"
    "tarn/cryptsetup" = "target:cryptsetup"
    "tarn/libtirpc"   = "target:libtirpc"
    "tarn/systemd"    = "target:systemd"
    "tarn/zfs"        = "target:zfs"
    "tarn/linux"      = "target:linux"
    "tarn/lz4"        = "target:lz4"
    "tarn/erofs-utils" = "target:erofs-utils"
    "tarn/crun"        = "target:crun"
    "tarn/libnl"       = "target:libnl"
    "tarn/rpcbind"     = "target:rpcbind"
    "tarn/nfs-utils"   = "target:nfs-utils"
    "tarn/smartmontools" = "target:smartmontools"
  }
  secret = [
    "id=image_key,src=${TARN_IMAGE_KEY}",
    "id=image_cert,src=${TARN_IMAGE_CERT}",
  ]
  output = ["type=local,dest=image/output/${IMAGE_VERSION}"]
}
