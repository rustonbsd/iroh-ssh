use crate::{Builder, Inner, IrohSsh, cli::SshOpts, shutdown_signal};
use std::{ffi::OsString, io, path::Path, process::Stdio, time::Duration};

use anyhow::bail;
use ed25519_dalek::SECRET_KEY_LENGTH;
use homedir::my_home;
use iroh_mainline_address_lookup::DhtAddressLookup;
use iroh_mdns_sd::MdnsAddressLookup;
use regex::Regex;
use std::sync::Arc;

use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayUrl, SecretKey,
    endpoint::{
        ConnectOptions, Connection, QuicTransportConfig, RecvStream, RelayMode, SendStream, VarInt,
    },
    protocol::{ProtocolHandler, Router},
};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, Command},
};

const COPY_BUFFER_SIZE: usize = 64 * 1024;
const STREAM_RECEIVE_WINDOW: u32 = 4 * 1024 * 1024;
const PIGEONS_ALPN: &[u8] = b"/pigeons/0";

impl Builder {
    pub fn new() -> Self {
        Self {
            secret_key: SecretKey::generate().to_bytes(),
            accept_incoming: false,
            accept_port: None,
            key_dir: None,
            relay_urls: Vec::new(),
            extra_relay_urls: Vec::new(),
            skip_server_probe: false,
        }
    }

    pub fn accept_incoming(mut self, accept_incoming: bool) -> Self {
        self.accept_incoming = accept_incoming;
        self
    }

    pub fn skip_server_probe(mut self, skip_server_probe: bool) -> Self {
        self.skip_server_probe = skip_server_probe;
        self
    }

    pub fn accept_port(mut self, accept_port: u16) -> Self {
        self.accept_port = Some(accept_port);
        self
    }

    pub fn secret_key(mut self, secret_key: &[u8; SECRET_KEY_LENGTH]) -> Self {
        self.secret_key = *secret_key;
        self
    }

    pub fn relay_urls(mut self, urls: Vec<RelayUrl>) -> Self {
        self.relay_urls = urls;
        self
    }

    pub fn extra_relay_urls(mut self, urls: Vec<RelayUrl>) -> Self {
        self.extra_relay_urls = urls;
        self
    }

    pub fn key_dir(mut self, key_dir: Option<std::path::PathBuf>) -> Self {
        self.key_dir = key_dir;
        self
    }

    pub async fn dot_ssh_integration(mut self, persist: bool, service: bool) -> Self {
        tracing::info!(
            "dot_ssh_integration: persist={}, service={}",
            persist,
            service
        );

        match dot_ssh(
            &SecretKey::from_bytes(&self.secret_key),
            persist,
            service,
            self.key_dir.as_deref(),
        )
        .await
        {
            Ok(secret_key) => {
                tracing::info!("dot_ssh_integration: Successfully loaded/created SSH keys");
                self.secret_key = secret_key.to_bytes();
            }
            Err(e) => {
                tracing::error!(
                    "dot_ssh_integration: Failed to load/create SSH keys: {:#}",
                    e
                );
                eprintln!("Warning: Failed to load/create persistent SSH keys: {e:#}");
                eprintln!("Continuing with ephemeral keys...");
            }
        }
        self
    }

    pub async fn build(&mut self) -> anyhow::Result<IrohSsh> {
        // Iroh setup
        let secret_key = SecretKey::from_bytes(&self.secret_key);
        let mut builder = Endpoint::builder(iroh::endpoint::presets::N0)
            .secret_key(secret_key)
            .address_lookup(MdnsAddressLookup::builder().advertise(true))
            .transport_config(
                QuicTransportConfig::builder()
                    .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW))
                    .build(),
            );

        if !self.relay_urls.is_empty() {
            let relay_map = self.relay_urls.iter().cloned().collect();
            builder = builder.relay_mode(RelayMode::Custom(relay_map));
        } else if !self.extra_relay_urls.is_empty() {
            let relay_map = RelayMode::Default.relay_map();
            for url in &self.extra_relay_urls {
                relay_map.insert(url.clone(), Arc::new(RelayConfig::from(url.clone())));
            }
            builder = builder.relay_mode(RelayMode::Custom(relay_map));
        }

        let endpoint = builder.bind().await?;

        // We spawn this *after* the endpoint is bound because for some reason this blocks endpoint startup
        // in some conditions leading to a laggy feeling iroh-ssh. This way we block nothing and eventually
        // still get pkarr discovery.
        tokio::spawn({
            let endpoint = endpoint.clone();
            async move {
                endpoint.online().await;
                let Ok(addr_lookup) = endpoint.address_lookup() else {
                    tracing::warn!("Pkarr discovery setup failed");
                    return;
                };

                if let Ok(dht) = DhtAddressLookup::builder().build() {
                    addr_lookup.add(dht);
                }
            }
        });

        let mut iroh_ssh = IrohSsh {
            public_key: *endpoint.id().as_bytes(),
            secret_key: self.secret_key,
            inner: None,
            ssh_port: self.accept_port.unwrap_or(22),
        };

        let router = if self.accept_incoming {
            if !self.skip_server_probe
                && is_ssh_server_available(iroh_ssh.ssh_port, Duration::from_secs(10))
                    .await
                    .is_err()
            {
                eprintln!("SSH server not available on port {}, incoming connections will fail. Please ensure you have an SSH server installed and running on port {}.", iroh_ssh.ssh_port, iroh_ssh.ssh_port);
                bail!("no ssh server available on specified port")
            }
            Router::builder(endpoint.clone()).accept(IrohSsh::ALPN(), iroh_ssh.clone())
        } else {
            Router::builder(endpoint.clone())
        }
        .spawn();

        iroh_ssh.add_inner(endpoint, router);

        Ok(iroh_ssh)
    }
}

async fn is_ssh_server_available(port: u16, timeout: Duration) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, async {
        let stream = TcpStream::connect(format!("localhost:{port}")).await?;
        let mut reader = BufReader::new(stream);
        let mut line_buf = String::new();
        let regex = Regex::new(r"^SSH-\d+\.\d+-").expect("valid regex");

        loop {
            line_buf.clear();
            if reader.read_line(&mut line_buf).await? == 0 {
                bail!("SSH server closed the connection");
            }
            if regex.is_match(&line_buf) {
                reader.shutdown().await.ok();
                return Ok(());
            }
        }
    })
    .await?
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl IrohSsh {
    pub fn builder() -> Builder {
        Builder::new()
    }

    #[allow(non_snake_case)]
    pub fn ALPN() -> Vec<u8> {
        b"/iroh/ssh".to_vec()
    }

    fn add_inner(&mut self, endpoint: Endpoint, router: Router) {
        self.inner = Some(Inner { endpoint, router });
    }

    pub async fn start_ssh(
        &self,
        target: String,
        ssh_opts: SshOpts,
        remote_cmd: Vec<OsString>,
        relay_urls: &[String],
        extra_relay_urls: &[String],
    ) -> io::Result<Child> {
        let c_exe = std::env::current_exe()?;
        let mut cmd = build_ssh_command(
            &c_exe,
            target,
            ssh_opts,
            remote_cmd,
            relay_urls,
            extra_relay_urls,
        );

        let ssh_process = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;

        Ok(ssh_process)
    }

    pub async fn connect_pubkey(&self, endpoint_id: EndpointId) -> anyhow::Result<()> {
        let inner = self.inner.as_ref().expect("inner not set");
        let conn = connect_ssh(&inner.endpoint, endpoint_id).await?;
        let (iroh_send, iroh_recv) = conn.open_bi().await?;
        let stdin_to_iroh = copy_to_iroh(tokio::io::stdin(), iroh_send);
        let iroh_to_stdout = copy_from_iroh(iroh_recv, tokio::io::stdout());
        tokio::pin!(iroh_to_stdout);

        let copy_fut = async {
            tokio::select! {
                res = &mut iroh_to_stdout => res,
                // A failed write means the server stopped reading, and whatever it sent
                // before that is still worth receiving, so only the read side's errors matter.
                _ = stdin_to_iroh => iroh_to_stdout.await,
            }
        };

        // Keep reading after stdin closes, but don't wait for stdin once the server
        // is done: ssh only closes it after seeing EOF from us.
        tokio::select! {
            res = copy_fut => res?,
            // Close the connection so the server doesn't wait for an idle timeout.
            _ = shutdown_signal() => 0u64,
        };

        conn.close(0u32.into(), b"done");
        inner.endpoint.close().await;
        Ok(())
    }

    pub async fn connect_tcpip(&self, host_addr: &str) -> anyhow::Result<()> {
        let conn = tokio::net::TcpStream::connect(host_addr).await?;
        conn.set_nodelay(true)?;
        let (mut tcp_read, mut tcp_write) = conn.into_split();
        let stdin_to_tcp = async move {
            let res = copy_flush(&mut tokio::io::stdin(), &mut tcp_write).await;
            tcp_write.shutdown().await.ok();
            res
        };
        let tcp_to_stdout =
            async move { copy_flush(&mut tcp_read, &mut tokio::io::stdout()).await };

        let (_, _) = tokio::join!(stdin_to_tcp, tcp_to_stdout);
        Ok(())
    }

    pub fn endpoint_id(&self) -> EndpointId {
        self.inner.as_ref().expect("inner not set").endpoint.id()
    }

    pub fn router(&self) -> Option<Router> {
        self.inner.to_owned().map(|inner| inner.router)
    }
}

async fn connect_ssh(
    endpoint: &Endpoint,
    remote: impl Into<EndpointAddr>,
) -> anyhow::Result<Connection> {
    // Both protocols carry raw SSH on the first bidirectional stream.
    let options = ConnectOptions::new().with_additional_alpns(vec![PIGEONS_ALPN.to_vec()]);
    let connecting = endpoint
        .connect_with_opts(remote, &IrohSsh::ALPN(), options)
        .await?;
    Ok(connecting.await?)
}

fn build_ssh_command(
    iroh_ssh_exe: &Path,
    target: String,
    ssh_opts: SshOpts,
    remote_cmd: Vec<OsString>,
    relay_urls: &[String],
    extra_relay_urls: &[String],
) -> Command {
    let mut cmd = Command::new("ssh");

    let mut proxy_cmd = format!("{} proxy", iroh_ssh_exe.display());
    for url in relay_urls {
        proxy_cmd.push_str(&format!(" --relay-url {url}"));
    }
    for url in extra_relay_urls {
        proxy_cmd.push_str(&format!(" --extra-relay-url {url}"));
    }
    proxy_cmd.push_str(" %h:%p");
    cmd.arg("-o").arg(format!("ProxyCommand={proxy_cmd}"));

    if let Some(p) = ssh_opts.port {
        cmd.arg("-p").arg(p.to_string());
    }
    if let Some(u) = &ssh_opts.login_user {
        cmd.arg("-l").arg(u);
    }
    if let Some(id) = &ssh_opts.identity_file {
        cmd.arg("-i").arg(id);
    }
    for l in &ssh_opts.local_forward {
        cmd.arg("-L").arg(l);
    }
    for r in &ssh_opts.remote_forward {
        cmd.arg("-R").arg(r);
    }
    for o in &ssh_opts.options {
        cmd.arg("-o").arg(o);
    }
    if ssh_opts.agent {
        cmd.arg("-A");
    }
    if ssh_opts.no_agent {
        cmd.arg("-a");
    }
    if ssh_opts.x11_trusted {
        cmd.arg("-Y");
    } else if ssh_opts.x11 {
        cmd.arg("-X");
    }
    if ssh_opts.no_cmd {
        cmd.arg("-N");
    }
    if ssh_opts.force_tty {
        cmd.arg("-t");
    }
    if ssh_opts.no_tty {
        cmd.arg("-T");
    }
    for _ in 0..ssh_opts.verbose {
        cmd.arg("-v");
    }
    if ssh_opts.quiet {
        cmd.arg("-q");
    }

    cmd.arg(target);

    if !remote_cmd.is_empty() {
        cmd.args(remote_cmd.iter());
    }

    cmd
}

impl ProtocolHandler for IrohSsh {
    async fn accept(&self, connection: Connection) -> Result<(), iroh::protocol::AcceptError> {
        let endpoint_id = connection.remote_id();

        match connection.accept_bi().await {
            Ok((iroh_send, iroh_recv)) => {
                println!("Accepted bidirectional stream from {endpoint_id}");

                match TcpStream::connect(format!("127.0.0.1:{}", self.ssh_port)).await {
                    Ok(mut ssh_stream) => {
                        ssh_stream.set_nodelay(true).ok();
                        println!("Connected to local SSH server on port {}", self.ssh_port);

                        let (local_read, local_write) = ssh_stream.split();

                        let ssh_to_iroh = copy_to_iroh(local_read, iroh_send);
                        let iroh_to_ssh = copy_from_iroh(iroh_recv, local_write);

                        let (_, _) = tokio::join!(ssh_to_iroh, iroh_to_ssh);
                    }
                    Err(e) => {
                        println!("Failed to connect to SSH server: {e}");
                    }
                }
            }
            Err(e) => {
                println!("Failed to accept bidirectional stream: {e}");
            }
        }

        Ok(())
    }
}

/// Copy from a reader to an iroh stream, then finish the stream.
async fn copy_to_iroh(mut from: impl AsyncRead + Unpin, mut send: SendStream) -> io::Result<u64> {
    let res = copy_flush(&mut from, &mut send).await;
    send.finish().ok();
    res
}

/// Copy from an iroh stream to a writer, then shut the writer down.
async fn copy_from_iroh(mut recv: RecvStream, mut to: impl AsyncWrite + Unpin) -> io::Result<u64> {
    let res = copy_flush(&mut recv, &mut to).await;
    to.shutdown().await.ok();
    res
}

/// Copy data from reader to writer, flushing after every write.
/// Unlike `tokio::io::copy` (which buffers 8KB before flushing),
/// this ensures interactive data like SSH keystrokes are forwarded
/// immediately.
pub(crate) async fn copy_flush<R, W>(reader: &mut R, writer: &mut W) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; COPY_BUFFER_SIZE];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(total);
        }
        writer.write_all(&buf[..n]).await?;
        writer.flush().await?;
        total += n as u64;
    }
}

pub async fn dot_ssh(
    default_secret_key: &SecretKey,
    persist: bool,
    _service: bool,
    key_dir: Option<&Path>,
) -> anyhow::Result<SecretKey> {
    tracing::info!(
        "dot_ssh: Function called, persist={}, service={}, key_dir={:?}",
        persist,
        _service,
        key_dir,
    );

    #[allow(unused_mut)]
    let mut ssh_dir = if let Some(dir) = key_dir {
        dir.to_path_buf()
    } else {
        let distro_home = my_home()?.ok_or_else(|| anyhow::anyhow!("home directory not found"))?;
        distro_home.join(".ssh")
    };

    // Only apply service-specific overrides when no explicit key_dir is set
    if key_dir.is_none() {
        // For now linux services are installed as "sudo'er" so
        // we need to use the root .ssh directory
        #[cfg(target_os = "linux")]
        if _service {
            ssh_dir = std::path::PathBuf::from("/root/.ssh");
        }

        // Windows virtual service account profile location for NT SERVICE\iroh-ssh
        #[cfg(target_os = "windows")]
        if _service {
            ssh_dir = std::path::PathBuf::from(crate::service::WindowsService::SERVICE_SSH_DIR);
            tracing::info!("dot_ssh: Using service SSH dir: {}", ssh_dir.display());

            // Ensure directory exists when running as service
            if !ssh_dir.exists() {
                tracing::info!("dot_ssh: Service SSH dir doesn't exist, creating it");
                fs::create_dir_all(&ssh_dir).await?;
            }
        }
    }

    let pub_key = ssh_dir.join("irohssh_ed25519.pub");
    let priv_key = ssh_dir.join("irohssh_ed25519");

    tracing::debug!("dot_ssh: ssh_dir exists = {}", ssh_dir.exists());
    tracing::debug!("dot_ssh: pub_key path = {}", pub_key.display());
    tracing::debug!("dot_ssh: priv_key path = {}", priv_key.display());

    match (ssh_dir.exists(), persist) {
        (false, false) => {
            tracing::error!(
                "dot_ssh: ssh_dir does not exist and persist=false: {}",
                ssh_dir.display()
            );
            bail!(
                "key directory {} does not exist, use --persist flag to create it",
                ssh_dir.display()
            )
        }
        (false, true) => {
            tracing::info!("dot_ssh: Creating ssh_dir: {}", ssh_dir.display());
            fs::create_dir_all(&ssh_dir).await?;
            println!("[INFO] created .ssh folder: {}", ssh_dir.display());
            Box::pin(dot_ssh(default_secret_key, persist, _service, key_dir)).await
        }
        (true, true) => {
            tracing::info!("dot_ssh: Branch (true, true) - directory exists, persist enabled");
            tracing::debug!("dot_ssh: pub_key.exists() = {}", pub_key.exists());
            tracing::debug!("dot_ssh: priv_key.exists() = {}", priv_key.exists());

            // check pub and priv key already exists
            if pub_key.exists() && priv_key.exists() {
                tracing::info!("dot_ssh: Keys exist, reading them");
                // read secret key
                if let Ok(secret_key) = fs::read(priv_key.clone()).await {
                    let mut sk_bytes = [0u8; SECRET_KEY_LENGTH];
                    sk_bytes.copy_from_slice(z32::decode(secret_key.as_slice())?.as_slice());
                    Ok(SecretKey::from_bytes(&sk_bytes))
                } else {
                    bail!("failed to read secret key from {}", priv_key.display())
                }
            } else {
                tracing::info!("dot_ssh: Keys don't exist, creating new keys");
                tracing::debug!("dot_ssh: Writing to pub_key: {}", pub_key.display());
                tracing::debug!("dot_ssh: Writing to priv_key: {}", priv_key.display());

                let secret_key = default_secret_key.clone();
                let public_key = secret_key.public();

                match fs::write(&pub_key, z32::encode(public_key.as_bytes())).await {
                    Ok(_) => {
                        tracing::info!("dot_ssh: Successfully wrote pub_key");
                    }
                    Err(e) => {
                        tracing::error!(
                            "dot_ssh: Failed to write pub_key: {} (error kind: {:?})",
                            e,
                            e.kind()
                        );
                        return Err(e.into());
                    }
                }

                match fs::write(&priv_key, z32::encode(&secret_key.to_bytes())).await {
                    Ok(_) => {
                        tracing::info!("dot_ssh: Successfully wrote priv_key");
                    }
                    Err(e) => {
                        tracing::error!(
                            "dot_ssh: Failed to write priv_key: {} (error kind: {:?})",
                            e,
                            e.kind()
                        );
                        return Err(e.into());
                    }
                }

                Ok(secret_key)
            }
        }
        (true, false) => {
            // check pub and priv key already exists
            if pub_key.exists() && priv_key.exists() {
                // read secret key
                if let Ok(secret_key) = fs::read(priv_key.clone()).await {
                    let mut sk_bytes = [0u8; SECRET_KEY_LENGTH];
                    sk_bytes.copy_from_slice(z32::decode(secret_key.as_slice())?.as_slice());
                    return Ok(SecretKey::from_bytes(&sk_bytes));
                }
            }
            bail!(
                "no iroh-ssh keys found in {}, use --persist flag to create it",
                ssh_dir.display()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use iroh::endpoint::presets;

    #[tokio::test]
    async fn client_connects_to_iroh_ssh_and_pigeons() -> anyhow::Result<()> {
        for alpn in [b"/iroh/ssh".as_slice(), b"/pigeons/0"] {
            tokio::time::timeout(Duration::from_secs(5), exchange_banner(alpn)).await??;
        }
        Ok(())
    }

    async fn exchange_banner(alpn: &[u8]) -> anyhow::Result<()> {
        let server = Endpoint::builder(presets::Minimal)
            .alpns(vec![alpn.to_vec()])
            .bind()
            .await?;
        let client = Endpoint::builder(presets::Minimal).bind().await?;
        let accept = async {
            let incoming = server.accept().await.expect("server closed");
            anyhow::Ok(incoming.await?)
        };
        let (outgoing, incoming) = tokio::try_join!(connect_ssh(&client, server.addr()), accept)?;
        assert_eq!(incoming.alpn(), alpn);

        const BANNER: &[u8] = b"SSH-2.0-client\r\n";
        let (mut send, _) = outgoing.open_bi().await?;
        send.write_all(BANNER).await?;
        let (_, mut recv) = incoming.accept_bi().await?;
        let mut buf = [0; BANNER.len()];
        recv.read_exact(&mut buf).await?;
        assert_eq!(buf, BANNER);
        Ok(())
    }

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn login_user_flag_is_passed_to_ssh() {
        let opts = SshOpts {
            login_user: Some("alice".to_string()),
            ..Default::default()
        };

        let cmd = build_ssh_command(
            Path::new("/usr/bin/iroh-ssh"),
            "endpoint123".to_string(),
            opts,
            Vec::new(),
            &[],
            &[],
        );

        let args = args_of(&cmd);
        let l_pos = args.iter().position(|a| a == "-l").expect("-l not found");
        assert_eq!(args[l_pos + 1], "alice");
    }

    #[test]
    fn rsync_invocation_parses_and_builds() {
        // Mirrors `rsync -e iroh-ssh /local user@<id>:/remote`, which invokes:
        //   iroh-ssh -l alice <endpoint_id> rsync --server -e.LsfxCIvu . /tmp/dest
        let cli = crate::cli::Cli::try_parse_from([
            "iroh-ssh",
            "-l",
            "alice",
            "endpoint123",
            "rsync",
            "--server",
            "-e.LsfxCIvu",
            ".",
            "/tmp/dest",
        ])
        .expect("CLI should accept rsync's invocation pattern");

        assert_eq!(cli.target.as_deref(), Some("endpoint123"));
        assert_eq!(cli.ssh.login_user.as_deref(), Some("alice"));
        let remote_cmd_raw = cli.remote_cmd.unwrap_or_default();
        let remote_cmd: Vec<String> = remote_cmd_raw
            .iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            remote_cmd,
            vec!["rsync", "--server", "-e.LsfxCIvu", ".", "/tmp/dest"]
        );

        let cmd = build_ssh_command(
            Path::new("/usr/bin/iroh-ssh"),
            cli.target.unwrap(),
            cli.ssh,
            remote_cmd_raw,
            &[],
            &[],
        );
        let args = args_of(&cmd);

        // -l alice should appear before the host arg
        let host_pos = args
            .iter()
            .position(|a| a == "endpoint123")
            .expect("host arg not found");
        let l_pos = args.iter().position(|a| a == "-l").expect("-l not found");
        assert!(l_pos < host_pos);
        assert_eq!(args[l_pos + 1], "alice");

        // remote command should follow the host
        assert_eq!(args[host_pos + 1], "rsync");
        assert_eq!(args[host_pos + 2], "--server");
        assert_eq!(args[host_pos + 3], "-e.LsfxCIvu");
    }

    #[tokio::test]
    async fn copy_flush_flushes_without_a_newline_or_eof() {
        let (mut input, mut reader) = tokio::io::duplex(64);
        let (output, mut sink) = tokio::io::duplex(COPY_BUFFER_SIZE);
        let mut writer = tokio::io::BufWriter::new(output);

        let copy = tokio::spawn(async move { copy_flush(&mut reader, &mut writer).await });

        input.write_all(b"no newline").await.unwrap();
        let mut received = [0; 10];
        tokio::time::timeout(Duration::from_secs(5), sink.read_exact(&mut received))
            .await
            .expect("data should arrive while the input is still open")
            .unwrap();
        assert_eq!(&received, b"no newline");

        drop(input);
        copy.await.unwrap().unwrap();
    }
}
