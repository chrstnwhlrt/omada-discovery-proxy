//! # Omada Discovery Proxy
//!
//! A lightweight proxy for TP-Link Omada EAP device discovery.
//!
//! ## Problem
//!
//! Omada Controller in Kubernetes (without hostNetwork) cannot receive UDP broadcasts
//! sent to 255.255.255.255:29810. EAP devices use the UDP source address of the
//! discovery response to determine where to connect - not the IP in the JSON payload.
//!
//! ## Solution
//!
//! This proxy runs on the host and:
//! 1. Receives EAP discovery broadcasts on 255.255.255.255:29810
//! 2. Forwards them to the actual Omada Controller (via `LoadBalancer` IP)
//! 3. Relays the controller's response back with a spoofed source IP
//!
//! This ensures the controller properly registers devices and maintains session state,
//! while EAPs connect to the correct `LoadBalancer` IP.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pnet::packet::ip::IpNextHeaderProtocols;
use pnet::packet::ipv4::{Ipv4Flags, MutableIpv4Packet};
use pnet::packet::udp::MutableUdpPacket;
use pnet::transport::{TransportChannelType, transport_channel};
use serde::Deserialize;
use socket2::{Domain, Protocol, Socket, Type};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_PORT: u16 = 29810;
const IPV4_HEADER_LEN: usize = 20;
const UDP_HEADER_LEN: usize = 8;
const FORWARD_TIMEOUT_MS: u64 = 500;

#[derive(Deserialize, Default)]
struct Header {
    mac: Option<String>,
}

#[derive(Deserialize, Default)]
struct DeviceInfo {
    ip: Option<String>,
}

#[derive(Deserialize, Default)]
struct Body {
    #[serde(rename = "deviceInfo")]
    device_info: Option<DeviceInfo>,
}

#[derive(Deserialize, Default)]
struct Request {
    header: Option<Header>,
    body: Option<Body>,
}

struct Config {
    controller_ip: Ipv4Addr,
    source_ip: Ipv4Addr,
    port: u16,
}

fn parse_request(data: &[u8]) -> (String, String) {
    if data.len() < 4 {
        return ("unknown".into(), "unknown".into());
    }

    let len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if data.len() < 4 + len {
        return ("unknown".into(), "unknown".into());
    }

    let req: Request = serde_json::from_slice(&data[4..4 + len]).unwrap_or_default();

    let mac = req
        .header
        .and_then(|h| h.mac)
        .unwrap_or_else(|| "unknown".into());

    let ip = req
        .body
        .and_then(|b| b.device_info)
        .and_then(|d| d.ip)
        .unwrap_or_else(|| "unknown".into());

    (mac, ip)
}

/// Calculate UDP checksum with pseudo-header
#[allow(clippy::cast_possible_truncation)]
fn udp_checksum(src: Ipv4Addr, dst: Ipv4Addr, udp_packet: &[u8]) -> u16 {
    let mut sum: u32 = 0;

    // Pseudo-header
    let src_octets = src.octets();
    let dst_octets = dst.octets();
    sum += u32::from(src_octets[0]) << 8 | u32::from(src_octets[1]);
    sum += u32::from(src_octets[2]) << 8 | u32::from(src_octets[3]);
    sum += u32::from(dst_octets[0]) << 8 | u32::from(dst_octets[1]);
    sum += u32::from(dst_octets[2]) << 8 | u32::from(dst_octets[3]);
    sum += u32::from(IpNextHeaderProtocols::Udp.0);
    sum += udp_packet.len() as u32;

    // UDP header + data (excluding checksum field which should be 0)
    let mut i = 0;
    while i < udp_packet.len() {
        let word = if i + 1 < udp_packet.len() {
            u32::from(udp_packet[i]) << 8 | u32::from(udp_packet[i + 1])
        } else {
            u32::from(udp_packet[i]) << 8
        };
        sum += word;
        i += 2;
    }

    // Fold 32-bit sum to 16 bits
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }

    !sum as u16
}

/// Send UDP packet with spoofed source IP using raw socket
fn send_spoofed_udp(
    tx: &mut pnet::transport::TransportSender,
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    payload: &[u8],
) -> std::io::Result<()> {
    let total_len = IPV4_HEADER_LEN + UDP_HEADER_LEN + payload.len();
    let mut buffer = vec![0u8; total_len];

    // Build UDP packet first (need it for checksum)
    let udp_len = UDP_HEADER_LEN + payload.len();
    let mut udp_buffer = vec![0u8; udp_len];
    {
        let mut udp_packet = MutableUdpPacket::new(&mut udp_buffer).unwrap();
        udp_packet.set_source(src_port);
        udp_packet.set_destination(dst_port);
        #[allow(clippy::cast_possible_truncation)]
        udp_packet.set_length(udp_len as u16);
        udp_packet.set_checksum(0);
        udp_packet.set_payload(payload);
    }

    // Calculate and set UDP checksum
    let checksum = udp_checksum(src_ip, dst_ip, &udp_buffer);
    {
        let mut udp_packet = MutableUdpPacket::new(&mut udp_buffer).unwrap();
        udp_packet.set_checksum(checksum);
    }

    // Build IP packet
    {
        let mut ip_packet = MutableIpv4Packet::new(&mut buffer).unwrap();
        ip_packet.set_version(4);
        ip_packet.set_header_length(5);
        ip_packet.set_dscp(0);
        ip_packet.set_ecn(0);
        #[allow(clippy::cast_possible_truncation)]
        ip_packet.set_total_length(total_len as u16);
        ip_packet.set_identification(0);
        ip_packet.set_flags(Ipv4Flags::DontFragment);
        ip_packet.set_fragment_offset(0);
        ip_packet.set_ttl(64);
        ip_packet.set_next_level_protocol(IpNextHeaderProtocols::Udp);
        ip_packet.set_source(src_ip);
        ip_packet.set_destination(dst_ip);
        ip_packet.set_checksum(0); // Kernel calculates this
        ip_packet.set_payload(&udp_buffer);
    }

    tx.send_to(
        MutableIpv4Packet::new(&mut buffer).unwrap(),
        std::net::IpAddr::V4(dst_ip),
    )?;
    Ok(())
}

/// Forward discovery request to controller and get response
fn forward_to_controller(
    controller_ip: Ipv4Addr,
    port: u16,
    request: &[u8],
) -> std::io::Result<Vec<u8>> {
    let forward_socket = UdpSocket::bind("0.0.0.0:0")?;
    forward_socket.set_read_timeout(Some(Duration::from_millis(FORWARD_TIMEOUT_MS)))?;

    let controller_addr = SocketAddrV4::new(controller_ip, port);
    forward_socket.send_to(request, controller_addr)?;

    let mut response_buf = [0u8; 4096];
    let (len, _) = forward_socket.recv_from(&mut response_buf)?;

    Ok(response_buf[..len].to_vec())
}

fn print_usage(program: &str) {
    eprintln!("Omada Discovery Proxy v{VERSION}");
    eprintln!();
    eprintln!("Usage: {program} --ip <CONTROLLER_IP> [OPTIONS]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  -i, --ip <IP>         Controller IP (required)");
    eprintln!("  -s, --source-ip <IP>  Source IP for responses (default: controller IP)");
    eprintln!("  -p, --port <PORT>     Listen port (default: {DEFAULT_PORT})");
    eprintln!("  -v, --version         Show version");
    eprintln!("  -h, --help            Show this help");
}

fn parse_args() -> Option<Config> {
    let args: Vec<String> = std::env::args().collect();
    let mut ip: Option<Ipv4Addr> = None;
    let mut source_ip: Option<Ipv4Addr> = None;
    let mut port = DEFAULT_PORT;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage(&args[0]);
                return None;
            }
            "-v" | "--version" => {
                eprintln!("omada-discovery-proxy {VERSION}");
                return None;
            }
            "-i" | "--ip" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("Error: --ip requires a value");
                    return None;
                }
                if let Ok(addr) = args[i].parse::<Ipv4Addr>() {
                    ip = Some(addr);
                } else {
                    eprintln!("Error: invalid IP address: {}", args[i]);
                    return None;
                }
            }
            "-s" | "--source-ip" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("Error: --source-ip requires a value");
                    return None;
                }
                if let Ok(addr) = args[i].parse::<Ipv4Addr>() {
                    source_ip = Some(addr);
                } else {
                    eprintln!("Error: invalid source IP address: {}", args[i]);
                    return None;
                }
            }
            "-p" | "--port" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("Error: --port requires a value");
                    return None;
                }
                match args[i].parse() {
                    Ok(p) => port = p,
                    Err(_) => {
                        eprintln!("Error: invalid port number: {}", args[i]);
                        return None;
                    }
                }
            }
            other => {
                eprintln!("Error: unknown option: {other}");
                print_usage(&args[0]);
                return None;
            }
        }
        i += 1;
    }

    let Some(controller_ip) = ip else {
        eprintln!("Error: --ip is required");
        print_usage(&args[0]);
        return None;
    };

    // Default source_ip to controller_ip if not specified
    let source_ip = source_ip.unwrap_or(controller_ip);

    Some(Config {
        controller_ip,
        source_ip,
        port,
    })
}

fn run(config: &Config) -> std::io::Result<()> {
    // Create receive socket with socket2 for SO_REUSEADDR support
    let socket2 = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket2.set_reuse_address(true)?;
    socket2.set_broadcast(true)?;

    let bind_addr = SocketAddrV4::new(Ipv4Addr::BROADCAST, config.port);
    socket2.bind(&bind_addr.into())?;

    let socket: UdpSocket = socket2.into();
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;

    // Create raw socket for sending spoofed UDP
    let (mut tx, _rx) = transport_channel(
        4096,
        TransportChannelType::Layer3(IpNextHeaderProtocols::Udp),
    )
    .map_err(std::io::Error::other)?;

    println!("Omada Discovery Proxy v{VERSION}");
    println!("  Controller IP: {}", config.controller_ip);
    println!("  Source IP:     {}", config.source_ip);
    println!("  Listening on:  255.255.255.255:{}", config.port);
    println!("  Mode:          Forwarding to controller");
    println!("Waiting for EAP broadcasts...\n");

    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();

    ctrlc::set_handler(move || {
        println!("Shutting down...");
        r.store(false, Ordering::SeqCst);
    })
    .ok();

    let mut buf = [0u8; 4096];

    while running.load(Ordering::SeqCst) {
        let (len, addr) = match socket.recv_from(&mut buf) {
            Ok(result) => result,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => {
                eprintln!("Receive error: {e}");
                continue;
            }
        };

        let (mac, device_ip) = parse_request(&buf[..len]);
        println!("[{mac}] Discovery from {device_ip}");

        // Extract destination IP and port from the sender's address
        let dst_ip = match addr {
            std::net::SocketAddr::V4(v4) => *v4.ip(),
            std::net::SocketAddr::V6(_) => {
                eprintln!("[{mac}] IPv6 not supported");
                continue;
            }
        };
        let dst_port = addr.port();

        // Forward to controller and get response
        let response = match forward_to_controller(config.controller_ip, config.port, &buf[..len]) {
            Ok(resp) => {
                println!("[{mac}] -> Controller responded ({} bytes)", resp.len());
                resp
            }
            Err(e) => {
                eprintln!("[{mac}] -> Controller forward failed: {e}");
                continue;
            }
        };

        // Send controller's response back with spoofed source IP
        match send_spoofed_udp(
            &mut tx,
            config.source_ip,
            config.port,
            dst_ip,
            dst_port,
            &response,
        ) {
            Ok(()) => {
                println!(
                    "[{mac}] -> Relayed from {} ({} bytes)",
                    config.source_ip,
                    response.len()
                );
            }
            Err(e) => {
                eprintln!("[{mac}] Failed to relay: {e}");
            }
        }
    }

    Ok(())
}

fn main() {
    let Some(config) = parse_args() else {
        std::process::exit(1);
    };

    if let Err(e) = run(&config) {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}
