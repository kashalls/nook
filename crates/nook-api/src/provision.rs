//! What a provisioner signs, as it goes over the wire.

use crate::pki::approval::Change;
use crate::v1alpha1::{VolumeChange, volume_change as msg};

impl From<Change> for VolumeChange {
    fn from(c: Change) -> Self {
        let change = match c {
            Change::CreateFiles { name, size } => {
                msg::Change::CreateFiles(msg::CreateFiles { name, size })
            }
            Change::CreateBlock { name, size, sparse } => {
                msg::Change::CreateBlock(msg::CreateBlock { name, size, sparse })
            }
            Change::Grow { name, size } => msg::Change::Grow(msg::Grow { name, size }),
            Change::Publish { name, host } => msg::Change::Publish(msg::Publish { name, host }),
            Change::Unpublish { name, host } => {
                msg::Change::Unpublish(msg::Unpublish { name, host })
            }
            Change::Destroy { name } => msg::Change::Destroy(msg::Destroy { name }),
        };
        Self {
            change: Some(change),
        }
    }
}

impl VolumeChange {
    /// `None` for a change that this version doesn't know.
    pub fn known(self) -> Option<Change> {
        Some(match self.change? {
            msg::Change::CreateFiles(c) => Change::CreateFiles {
                name: c.name,
                size: c.size,
            },
            msg::Change::CreateBlock(c) => Change::CreateBlock {
                name: c.name,
                size: c.size,
                sparse: c.sparse,
            },
            msg::Change::Grow(c) => Change::Grow {
                name: c.name,
                size: c.size,
            },
            msg::Change::Publish(c) => Change::Publish {
                name: c.name,
                host: c.host,
            },
            msg::Change::Unpublish(c) => Change::Unpublish {
                name: c.name,
                host: c.host,
            },
            msg::Change::Destroy(c) => Change::Destroy { name: c.name },
        })
    }
}
