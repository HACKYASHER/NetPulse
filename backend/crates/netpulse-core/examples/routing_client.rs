//! Owned routing fixture. Never shipped with the application.
use std::{
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, TcpStream, UdpSocket},
    time::Duration,
};
fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "--udp") {
        udp_probe(args[2].parse().unwrap(), args[3].parse().unwrap());
        return;
    }
    let mut socket = TcpStream::connect(format!("127.0.0.1:{}", args[1])).unwrap();
    println!(
        "source={} pid={}",
        socket.local_addr().unwrap(),
        std::process::id()
    );
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    write!(socket,"GET http://127.0.0.1:{}/fixture HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",args[2],args[2]).unwrap();
    let mut response = String::new();
    let _ = socket.read_to_string(&mut response);
    println!("{}", response.lines().next().unwrap_or("NO RESPONSE"));
}

fn udp_probe(proxy: u16, destination: u16) {
    let limit = Duration::from_secs(3);
    let mut control = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy)).unwrap();
    control.set_read_timeout(Some(limit)).unwrap();
    control.set_write_timeout(Some(limit)).unwrap();
    control.write_all(&[5, 1, 0]).unwrap();
    let mut method = [0; 2];
    control.read_exact(&mut method).unwrap();
    assert_eq!(method, [5, 0]);

    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    udp.set_read_timeout(Some(limit)).unwrap();
    let [high, low] = udp.local_addr().unwrap().port().to_be_bytes();
    // SOCKS5 UDP ASSOCIATE for this fixture's own loopback socket.
    control.write_all(&[5, 3, 0, 1, 127, 0, 0, 1, high, low]).unwrap();
    let mut reply = [0; 10];
    control.read_exact(&mut reply).unwrap();
    assert_eq!(reply[..4], [5, 0, 0, 1]);
    let relay = Ipv4Addr::new(reply[4], reply[5], reply[6], reply[7]);
    assert!(relay.is_loopback() || relay.is_unspecified());
    udp.connect((Ipv4Addr::LOCALHOST, u16::from_be_bytes([reply[8], reply[9]]))).unwrap();

    let [high, low] = destination.to_be_bytes();
    let mut request = vec![0, 0, 0, 1, 127, 0, 0, 1, high, low];
    request.extend_from_slice(b"NetPulse UDP fixture");
    udp.send(&request).unwrap();
    let mut response = [0; 128];
    match udp.recv(&mut response) {
        Ok(length) => {
            assert_eq!(&response[..length], request.as_slice());
            println!("UDP ECHO");
        }
        Err(error) if matches!(
            error.kind(),
            ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::ConnectionReset | ErrorKind::ConnectionRefused
        ) => println!("NO UDP RESPONSE"),
        Err(error) => panic!("UDP receive failed: {error}"),
    }
}
