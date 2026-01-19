# Omada Discovery Proxy

A lightweight discovery proxy for TP-Link Omada EAP devices. Forwards discovery broadcasts to the Omada Controller and relays responses with a spoofed source IP.

## Problem

When running Omada Controller in Kubernetes (without `hostNetwork`), the controller cannot receive UDP broadcasts sent to `255.255.255.255:29810`. This prevents EAP devices from discovering the controller.

**Critical insight:** EAP devices use the **UDP source address** of the discovery response (not the IP in the JSON payload) to determine where to connect. Simply responding with fake discovery packets doesn't work reliably - the controller must receive the actual discovery request to properly register the device and establish session state.

### Why Forwarding is Required

Early versions of this tool generated fake discovery responses. This worked for initial device adoption but caused problems:

1. **Session State Mismatch**: After controller restart, EAPs tried to reconnect with stale session data (`seq` numbers). The controller had no record of these sessions and rejected the connections.

2. **Adoption Loops**: The controller logged `"receive discovery when adopting, times[3] reach limit, set adopt fail"` because it was receiving discovery broadcasts during adoption without having initiated the discovery itself.

3. **Disconnected Devices**: EAPs showed as "Disconnected" in the UI despite successful TCP connections, because the controller never properly registered them during discovery.

**Solution**: Forward discovery requests to the actual controller so it can:
- Register the device in its discovery table
- Initialize proper session state
- Generate authentic discovery responses

The proxy then relays the controller's response back to the EAP with a spoofed source IP (the LoadBalancer IP), so the EAP connects to the correct address.

## Architecture

```
┌─────────────┐          ┌─────────────────┐          ┌─────────────────────┐
│   EAP       │  UDP     │  Discovery      │  UDP     │  Omada Controller   │
│   Device    │  29810   │  Proxy          │  29810   │  (Kubernetes)       │
│             │ ──────►  │  (Host)         │ ──────►  │  LoadBalancer IP    │
│             │          │                 │          │                     │
│             │  ◄────── │                 │  ◄────── │                     │
│             │  spoofed │                 │  real    │                     │
│             │  source  │                 │  response│                     │
└─────────────┘          └─────────────────┘          └─────────────────────┘

Discovery flow:
1. EAP broadcasts to 255.255.255.255:29810
2. Proxy receives broadcast (runs on host, not in container)
3. Proxy forwards request to controller's LoadBalancer IP
4. Controller responds with discovery data
5. Proxy relays response to EAP with spoofed source IP (LoadBalancer IP)
6. EAP connects to LoadBalancer IP for TCP communication (ports 29814, 8043)
```

## Requirements

- Linux (tested on Ubuntu, Raspberry Pi OS)
- Root privileges or `CAP_NET_RAW` capability (required for raw sockets / IP spoofing)
- Omada Controller accessible via LoadBalancer (UDP port 29810 must be exposed)

## Kubernetes Configuration

The Omada Controller service must expose UDP port 29810:

```yaml
apiVersion: v1
kind: Service
metadata:
  name: omada-devices
  namespace: infrastructure
spec:
  type: LoadBalancer
  ports:
    - name: eap-discovery
      port: 29810
      targetPort: 29810
      protocol: UDP
    - name: eap-manage
      port: 29814
      targetPort: 29814
      protocol: TCP
    - name: eap-adopt
      port: 8043
      targetPort: 8043
      protocol: TCP
  selector:
    app: omada-controller
```

Or patch an existing service:
```bash
kubectl patch svc omada-devices -n infrastructure --type='json' \
  -p='[{"op": "add", "path": "/spec/ports/-", "value": {"name": "discovery", "port": 29810, "targetPort": 29810, "protocol": "UDP"}}]'
```

## Usage

```
omada-discovery-proxy --ip <CONTROLLER_IP> [OPTIONS]

Options:
  -i, --ip <IP>         Controller IP address (required)
  -s, --source-ip <IP>  Source IP for relayed responses (default: same as --ip)
  -p, --port <PORT>     Listen/forward port (default: 29810)
  -v, --version         Show version
  -h, --help            Show help
```

### Example

```bash
# Running on host 192.168.0.225, controller at LoadBalancer IP 192.168.0.14
sudo ./omada-discovery-proxy --ip 192.168.0.14
```

Output:
```
Omada Discovery Proxy v1.0.0
  Controller IP: 192.168.0.14
  Source IP:     192.168.0.14
  Listening on:  255.255.255.255:29810
  Mode:          Forwarding to controller
Waiting for EAP broadcasts...

[50:D4:F7:42:D5:8C] Discovery from 192.168.0.70
[50:D4:F7:42:D5:8C] -> Controller responded (294 bytes)
[50:D4:F7:42:D5:8C] -> Relayed from 192.168.0.14 (294 bytes)
```

## Build

```bash
cargo build --release
```

The binary will be at `target/release/omada-discovery-proxy`.

### Cross-compile for Raspberry Pi

Install [cross](https://github.com/cross-rs/cross):
```bash
cargo install cross
```

Build for aarch64:
```bash
cross build --release --target aarch64-unknown-linux-gnu
```

## Installation

```bash
# Copy binary
sudo cp target/release/omada-discovery-proxy /usr/local/bin/

# Install systemd service
sudo cp omada-discovery-proxy.service /etc/systemd/system/omada-discovery-proxy.service

# Configure the service (set your controller IP)
sudo sed -i 's/<CONTROLLER_IP>/192.168.0.14/' \
    /etc/systemd/system/omada-discovery-proxy.service

# Enable and start
sudo systemctl daemon-reload
sudo systemctl enable --now omada-discovery-proxy

# Check status
sudo systemctl status omada-discovery-proxy
journalctl -u omada-discovery-proxy -f

# Open firewall (if applicable)
sudo ufw allow 29810/udp comment 'Omada EAP Discovery'
```

## Systemd Service

```ini
[Unit]
Description=Omada EAP Discovery Proxy
After=network.target

[Service]
Type=simple
ExecStart=/usr/local/bin/omada-discovery-proxy --ip 192.168.0.14
Restart=always
RestartSec=5
StandardOutput=journal
StandardError=journal
# Raw sockets require CAP_NET_RAW (or root)
AmbientCapabilities=CAP_NET_RAW

[Install]
WantedBy=multi-user.target
```

## Protocol Details

### Omada Discovery Protocol

- **Port**: UDP 29810
- **Message format**: 4-byte big-endian length prefix + JSON payload
- **Request** (from EAP):
  ```json
  {
    "header": {"mac": "AA-BB-CC-DD-EE-FF", ...},
    "body": {"deviceInfo": {"ip": "192.168.1.50", ...}, ...}
  }
  ```
- **Response** (from controller):
  ```json
  {
    "header": {"version": "1.3.0", "type": 2, "error": 0, "omadacId": "<ID>"},
    "body": {"omadacInfo": {"omadacIp": "<IP>", "omadacId": "<ID>"}}
  }
  ```

### EAP Connection Flow

1. EAP broadcasts discovery to 255.255.255.255:29810
2. EAP receives response with controller IP (from UDP source address)
3. EAP connects via TCP to controller:
   - Port 29814: Device management
   - Port 8043: Device adoption (HTTPS)
4. EAP sends "inform" packets with device state and `seq` numbers
5. Controller tracks session state and responds to inform packets

## Troubleshooting

### EAPs show as "Disconnected"

**Symptom**: EAPs appear in the controller but show "Disconnected" status.

**Possible causes**:
1. **Session state mismatch**: Controller was restarted and lost session data. Restart the EAPs or wait for them to retry.
2. **TCP port not exposed**: Ensure ports 29814 and 8043 are exposed on the LoadBalancer.
3. **Wrong source IP**: Check that the proxy is spoofing the correct IP (should match LoadBalancer IP).

### No discovery responses

**Symptom**: EAPs don't discover the controller at all.

**Check**:
```bash
# Is the proxy running?
sudo systemctl status omada-discovery-proxy

# Can the proxy reach the controller?
nc -u -v 192.168.0.14 29810

# Is the controller's UDP port exposed?
kubectl get svc omada-devices -n infrastructure -o yaml | grep -A5 "ports:"
```

### Controller not receiving discovery

**Symptom**: Proxy logs show "Controller forward failed: Connection refused" or timeout.

**Solution**:
1. Verify UDP port 29810 is added to the LoadBalancer service
2. Check if the controller pod is running: `kubectl get pods -n infrastructure`
3. Test UDP connectivity: `nc -u -v <controller-ip> 29810`

### Raw socket permission denied

**Symptom**: `Operation not permitted` when starting the proxy.

**Solution**:
```bash
# Option 1: Run as root
sudo ./omada-discovery-proxy --ip 192.168.0.14

# Option 2: Add capability
sudo setcap cap_net_raw+ep /usr/local/bin/omada-discovery-proxy

# Option 3: Use systemd with AmbientCapabilities (recommended)
# Already configured in the service file
```

### Debug with tcpdump

```bash
# Monitor discovery traffic
sudo tcpdump -i eth0 -n 'udp port 29810'

# Monitor EAP TCP connections
sudo tcpdump -i eth0 -n 'tcp port 29814 or tcp port 8043'
```

## Disclaimer

This project is not affiliated with, endorsed by, or connected to TP-Link Technologies Co., Ltd. in any way. "Omada" and "TP-Link" are trademarks of TP-Link Technologies Co., Ltd.

## License

MIT
