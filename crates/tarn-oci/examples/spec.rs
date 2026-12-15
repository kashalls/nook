//! Prints the `config.json` of a container for `tests/containers.sh`:
//! `spec UID SCRIPT`, with `data` mounted at `/data`.

fn main() {
    #[cfg(unix)]
    {
        use tarn_oci::{Config, Container, Mount, User};

        let mut args = std::env::args().skip(1);
        let uid = args.next().unwrap().parse().unwrap();
        let script = args.next().unwrap();
        let image = Config {
            env: vec!["PATH=/bin".into()],
            cmd: Some(vec!["sh".into(), "-euc".into(), script]),
            ..Config::default()
        };
        let container = Container {
            name: "container",
            image: &image,
            user: &User {
                uid,
                gid: uid,
                groups: vec![],
            },
            mounts: &[Mount {
                source: "data".into(),
                target: "/data".into(),
                read_only: false,
            }],
            capabilities: &[],
            architecture: if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "amd64"
            },
        };
        println!("{}", container.spec().unwrap());
    }
}
