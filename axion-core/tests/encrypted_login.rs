//! End-to-end encrypted and compressed offline login handshake.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axion_core::{Server, ServerConfig};
use axion_protocol::compression::{decode_compressed, frame_packet_compressed};
use axion_protocol::crypto::{CipherStream, RsaKeyPair};
use axion_protocol::{offline_uuid, Cursor, Writer, MAX_FRAME_LEN};

struct TestClient {
    stream: TcpStream,
    cipher: Option<CipherStream>,
    threshold: i32,
}

impl TestClient {
    fn connect(port: u16) -> Self {
        let deadline = SystemTime::now() + Duration::from_secs(5);
        loop {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)) {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return Self {
                    stream,
                    cipher: None,
                    threshold: -1,
                };
            }
            if SystemTime::now() >= deadline {
                panic!("server did not start listening");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn read_byte(&mut self) -> u8 {
        let mut byte = [0u8];
        self.stream.read_exact(&mut byte).unwrap();
        if let Some(cipher) = self.cipher.as_mut() {
            cipher.decrypt(&mut byte).unwrap();
        }
        byte[0]
    }

    fn read_varint(&mut self) -> i32 {
        let mut value = 0u32;
        for index in 0..5 {
            let byte = self.read_byte();
            value |= u32::from(byte & 0x7f) << (7 * index);
            if byte & 0x80 == 0 {
                return value as i32;
            }
        }
        panic!("varint too long");
    }

    fn read_frame(&mut self) -> (u32, Vec<u8>) {
        let len = self.read_varint();
        assert!(len > 0);
        let mut data = vec![0u8; len as usize];
        self.stream.read_exact(&mut data).unwrap();
        if let Some(cipher) = self.cipher.as_mut() {
            cipher.decrypt(&mut data).unwrap();
        }
        let payload = if self.threshold >= 0 {
            decode_compressed(&data, MAX_FRAME_LEN).unwrap()
        } else {
            data
        };
        let mut cursor = Cursor::new(&payload);
        let id = cursor.read_varint().unwrap() as u32;
        (id, cursor.read_rest().to_vec())
    }

    fn send(&mut self, id: u32, body: Vec<u8>) {
        let mut frame = frame_packet_compressed(id, &body, self.threshold);
        if let Some(cipher) = self.cipher.as_mut() {
            cipher.encrypt(&mut frame).unwrap();
        }
        self.stream.write_all(&frame).unwrap();
    }

    fn enable_encryption(&mut self, secret: &[u8]) {
        self.cipher = Some(CipherStream::new(secret).unwrap());
    }

    fn set_compression(&mut self, threshold: i32) {
        self.threshold = threshold;
    }
}

#[test]
fn encrypted_offline_login_reaches_play_state() {
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let plugins = std::env::temp_dir().join(format!("axion-encrypted-login-{nonce}"));
    fs::create_dir_all(&plugins).unwrap();
    let data_root = PathBuf::from(format!("axion-encrypted-login-data-{nonce}"));
    let _ = fs::remove_dir_all(&data_root);
    let config = ServerConfig {
        bind: "127.0.0.1".parse().unwrap(),
        port,
        data_root: data_root.clone(),
        plugins_dir: plugins.clone(),
        online_mode: false,
        encryption: true,
        compression_threshold: 256,
        spawn_chunk_radius: 0,
        ..ServerConfig::default()
    };
    let server = Server::new(config);
    let key: Arc<RsaKeyPair> = server.shared().rsa_key().unwrap();
    let shared = server.shared().clone();
    // The test owns the server exclusively on its own thread. Dynamic plugin
    // handles are intentionally not `Send`, but never leave that thread.
    struct ServerThread(Server);
    unsafe impl Send for ServerThread {}
    impl ServerThread {
        fn run(mut self) {
            self.0.run().unwrap();
        }
    }
    let server = ServerThread(server);
    let handle = thread::spawn(move || server.run());

    let mut client = TestClient::connect(port);
    let mut handshake = Writer::new();
    handshake
        .write_varint(777)
        .write_string("127.0.0.1")
        .write_u16(port)
        .write_varint(2);
    client.send(0x00, handshake.into_inner());

    let mut login_start = Writer::new();
    login_start
        .write_string("EncryptedTest")
        .write_bytes(&[0u8; 16]);
    client.send(0x00, login_start.into_inner());

    let (id, body) = client.read_frame();
    assert_eq!(id, 0x01, "expected Encryption Begin");
    let mut cursor = Cursor::new(&body);
    cursor.read_string().unwrap(); // server id
    assert_eq!(cursor.read_byte_array().unwrap(), key.public_der);
    let token = cursor.read_byte_array().unwrap();
    assert!(
        !cursor.read_bool().unwrap(),
        "offline mode must not authenticate"
    );

    let secret = [0x5au8; 16];
    assert_eq!(
        key.decrypt(&key.encrypt_public(&token).unwrap()).unwrap(),
        token
    );
    let mut response = Writer::new();
    response
        .write_byte_array(&key.encrypt_public(&secret).unwrap())
        .write_byte_array(&key.encrypt_public(&token).unwrap());
    client.send(0x01, response.into_inner());
    client.enable_encryption(&secret);

    let (id, body) = client.read_frame();
    assert_eq!(id, 0x03, "expected Set Compression");
    let threshold = Cursor::new(&body).read_varint().unwrap();
    assert_eq!(threshold, 256);
    client.set_compression(threshold);

    let (id, body) = client.read_frame();
    assert_eq!(id, 0x02, "expected Login Success");
    let mut success = Cursor::new(&body);
    assert_eq!(success.read_uuid().unwrap(), offline_uuid("EncryptedTest"));
    assert_eq!(success.read_string().unwrap(), "EncryptedTest");
    assert_eq!(success.read_varint().unwrap(), 0);

    client.send(0x03, Vec::new()); // login acknowledged
    assert_eq!(client.read_frame().0, 0x0d, "expected Feature Flags");
    assert_eq!(client.read_frame().0, 0x0f, "expected Known Packs");
    client.send(0x07, Vec::new()); // select known packs
    let mut registries = 0;
    let mut tags = false;
    loop {
        let (id, _) = client.read_frame();
        if id == 0x07 {
            registries += 1;
        }
        if id == 0x0e {
            tags = true;
        }
        if id == 0x03 {
            break;
        }
    }
    assert_eq!(
        registries, 30,
        "expected only vanilla synchronized registries"
    );
    assert!(tags, "expected Update Tags");

    shared.stop();
    handle.join().unwrap();
    fs::remove_dir_all(&plugins).unwrap();
    fs::remove_dir_all(&data_root).unwrap();
}
