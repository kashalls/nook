# Nook's own packages, built on StageX. Every stagex/* image comes from
# pins.hcl; packages name each other as nook/<name>.
#   docker buildx bake -f stagex/docker-bake.hcl -f stagex/pins.hcl
# Path to the module-signing key, a PEM private key and its certificate.
variable "NOOK_MODULE_KEY" {
  default = ""
}

variable "NOOK_COMMIT" {
  default = ""
}

variable "IMAGE_VERSION" {
  default = "0.0.0"
}

# The image signing key and certificate (PEM).
variable "NOOK_IMAGE_KEY" {
  default = ""
}

variable "NOOK_IMAGE_CERT" {
  default = ""
}

variable "SAMBA_TAGS" {
  default = "nook/samba"
}

variable "TOOLBOX_TAGS" {
  default = "nook/toolbox"
}

variable "CSI_TAGS" {
  default = "ghcr.io/kashalls/nook-csi:dev"
}

variable "WEB_TAGS" {
  default = "ghcr.io/kashalls/nook-web:dev"
}

group "default" {
  targets = ["libtirpc", "lz4", "erofs-utils", "lvm2", "popt", "cryptsetup", "systemd", "linux", "gpu-firmware", "zfs", "libnl", "rpcbind", "nfs-utils", "smartmontools", "crun"]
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
    "nook/lz4" = "target:lz4"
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
    "nook/lvm2" = "target:lvm2"
    "nook/popt" = "target:popt"
  }
}

target "systemd" {
  inherits = ["_package"]
  context  = "stagex/packages/systemd"
  contexts = {
    "nook/lvm2"       = "target:lvm2"
    "nook/cryptsetup" = "target:cryptsetup"
  }
}

target "linux" {
  inherits = ["_package"]
  context  = "stagex/packages/linux"
  secret   = ["id=module_key,src=${NOOK_MODULE_KEY}"]
}

target "gpu-firmware" {
  inherits = ["_package"]
  context  = "stagex/packages/gpu-firmware"
}

target "zfs" {
  inherits = ["_package"]
  context  = "stagex/packages/zfs"
  contexts = {
    "nook/libtirpc" = "target:libtirpc"
    "nook/systemd"  = "target:systemd"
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
    "nook/libtirpc" = "target:libtirpc"
    "nook/systemd"  = "target:systemd"
  }
}

target "nfs-utils" {
  inherits = ["_package"]
  context  = "stagex/packages/nfs-utils"
  contexts = {
    "nook/libnl"    = "target:libnl"
    "nook/libtirpc" = "target:libtirpc"
    "nook/systemd"  = "target:systemd"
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
    "nook/gnutls" = "target:gnutls"
  }
}

# The container image of the SMB workload, not part of the OS.
target "samba-image" {
  inherits = ["_package"]
  context  = "stagex/workloads/samba"
  contexts = {
    "nook/gnutls" = "target:gnutls"
    "nook/samba"  = "target:samba"
  }
  tags = split(",", SAMBA_TAGS)
}

# What `nookctl toolbox` runs.
target "toolbox-image" {
  inherits = ["_package"]
  context  = "stagex/workloads/toolbox"
  tags     = split(",", TOOLBOX_TAGS)
}

# The storage driver for Kubernetes, not part of the OS either.
target "csi-image" {
  inherits = ["_package"]
  context  = "stagex/workloads/csi"
  contexts = {
    "nook/source" = "."
  }
  tags = split(",", CSI_TAGS)
}

# The web UI, which runs anywhere that reaches the host.
target "web-image" {
  inherits = ["_package"]
  context  = "stagex/workloads/web"
  contexts = {
    "nook/source" = "."
  }
  tags = split(",", WEB_TAGS)
}

target "binaries" {
  context    = "."
  dockerfile = "stagex/nook.Containerfile"
  args = {
    NOOK_COMMIT = NOOK_COMMIT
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
    "nook/lvm2"       = "target:lvm2"
    "nook/popt"       = "target:popt"
    "nook/cryptsetup" = "target:cryptsetup"
    "nook/libtirpc"   = "target:libtirpc"
    "nook/systemd"    = "target:systemd"
    "nook/zfs"        = "target:zfs"
    "nook/linux"      = "target:linux"
    "nook/gpu-firmware" = "target:gpu-firmware"
    "nook/lz4"        = "target:lz4"
    "nook/erofs-utils" = "target:erofs-utils"
    "nook/crun"        = "target:crun"
    "nook/libnl"       = "target:libnl"
    "nook/rpcbind"     = "target:rpcbind"
    "nook/nfs-utils"   = "target:nfs-utils"
    "nook/smartmontools" = "target:smartmontools"
  }
  secret = [
    "id=image_key,src=${NOOK_IMAGE_KEY}",
    "id=image_cert,src=${NOOK_IMAGE_CERT}",
  ]
  output = ["type=local,dest=image/output/${IMAGE_VERSION}"]
}
