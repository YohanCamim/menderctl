use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    thread,
};

#[test]
fn an_explicit_token_file_takes_precedence_over_the_environment() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let token_file = std::env::temp_dir().join(format!("menderctl-{}", uuid::Uuid::new_v4()));
    std::fs::write(&token_file, "from-file\n").unwrap();

    thread::scope(|scope| {
        let child = scope.spawn(|| {
            let output = Command::new(env!("CARGO_BIN_EXE_menderctl"))
                .args(["--server", &server, "--token"])
                .arg(&token_file)
                .args(["devices", "list", "--raw"])
                .env("MENDER_TOKEN", "from-environment")
                .output()
                .unwrap();
            // Unblock the server if the command failed before connecting.
            let _ = std::net::TcpStream::connect(listener.local_addr().unwrap());
            output
        });
        let (mut socket, _) = listener.accept().unwrap();
        let mut buffer = [0_u8; 8192];
        let read = socket.read(&mut buffer).unwrap();
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]");
        drop(socket);
        let output = child.join().unwrap();
        let request = String::from_utf8_lossy(&buffer[..read]).to_lowercase();
        assert!(
            request.contains("authorization: bearer from-file"),
            "request: {request}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success());
    });
    std::fs::remove_file(token_file).unwrap();
}
