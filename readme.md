QUIC Workbench
==============

A command-line application written in Rust to simulate QUIC connections in different scenarios by specifying the network topology and QUIC parameters. The simulation creates one or more connections, issues a configurable number of requests from the client to the server, and streams the server's responses back to the client. The network topology consists of nodes and links specified in a JSON file. Events in the network such as link down/up, which corresponds to intermittence in deep space orbiter links, are also specified in a JSON file. While its initial goal was for deep space IP simulations, it can be used for any other scenario.

## Features

- Pure. No IO operations are made, everything happens in-memory within a single process.
- Time warping. The simulation's internal clock advances automatically to the next event, making the
  simulation complete in an instant (even in the presence of deep-space-like RTTs).
- Deterministic. Two runs with the same parameters yield the same output.
- Inspectable. Next to informative command-line output and statistics, the application generates a
  synthetic pcap file, so one can examine the traffic in more detail using Wireshark (the TLS keylog is embedded in the pcap so Wireshark can decrypt the QUIC traffic). Also, qlog files are generated to expose details of the QUIC connections (called `client.qlog` and `server.qlog`).
- Configurable network settings and QUIC parameters through reusable JSON config files (see
  `test-data` and [JSON config details](#json-config-details)).
- Configurable simulation behavior through command-line arguments (see `cargo run --release --
  --help`).

## Getting started

After [installing Rust](https://rustup.rs/), you can get started:

```bash
cd test-data/earth-spacecraft
cargo run --release -- simulate
```
By default, the tool uses the topology.json file in the current directory, implies that there are no events (interface up/down) and if no traffic.json file is specified, assumes a two nodes network with one link in between and tests a QUIC connection with 10 HTTP requests between the two nodes.

Here is an example of specifying the JSON files:

```bash
cargo run --release -- \
  simulate \
  --network-graph test-data/earth-mars/networkgraph-fullmars.json \
  --network-events test-data/earth-mars/events.json \
  --traffic test-data/earth-mars/request-response.traffic.json
```

Here's an example issuing a single request and receiving a 10 MiB response:

```bash
cargo run --release -- \
  simulate \
  --network-graph test-data/earth-mars/networkgraph-fullmars.json \
  --network-events test-data/earth-mars/events.json \
  --traffic test-data/earth-mars/request-response-big.traffic.json
```

Here's an example controlling the random seeds (which otherwise use a hardcoded constant):

```bash
cargo run --release -- \
  simulate \
  --network-graph test-data/earth-mars/networkgraph-fullmars.json \
  --network-events test-data/earth-mars/events.json \
  --traffic test-data/earth-mars/request-response.traffic.json \
  --network-rng-seed 1337 \
  --quinn-rng-seed 1234
```

Here's an example using random seeds derived from a source of entropy:

```bash
cargo run --release -- \
  simulate \
  --network-graph test-data/earth-mars/networkgraph-fullmars.json \
  --network-events test-data/earth-mars/events.json \
  --traffic test-data/earth-mars/request-response.traffic.json \
  --non-deterministic
```

## Network topology configuration

The topology configuration defines each node and each link of the network in a JSON file. See for instance
[networkgraph-fullmars.json](test-data/earth-mars/networkgraph-fullmars.json) and
[networkgraph-5nodes.json](test-data/earth-mars/networkgraph-5nodes.json)

### Meta Information

The top JSON object has a property "type" which must be set to "NetworkGraph" to identify a network topology configuration file. It also contains an array of "nodes" and an array of "links", as described below.

### Nodes

Each node is defined with the following properties:

- `id` (required): a unique identifier string.
- `buffer_size_bytes` (required): is the storage size of packets in transit while waiting for a link up event. This implements IP the store and forward capability as defined in [draft-many-tiptop-ip-architecture](https://datatracker.ietf.org/doc/draft-many-tiptop-ip-architecture/). Mandatory property.
- `interfaces` (required): is an array of network interfaces of this node. Each interface has an array of IP addresses and an array of routes. Mandatory property.
- `quic` (optional): the QUIC stack configuration of the node, as described below. Optional property.
- `packet_duplication_ratio`: The ratio of egress duplicated packets (the value must be between 0 and 1). This is similar to [tc netem duplicate parameter](https://man7.org/linux/man-pages/man8/tc-netem.8.html). Optional property. Default is 0.
- `packet_loss_ratio`: The ratio of egress lost packets (the
  value must be between 0 and 1). This is similar to [tc netem loss parameter](https://man7.org/linux/man-pages/man8/tc-netem.8.html). Optional property. Default is 0.

##### QUIC config

This workbench uses the [Quinn QUIC stack](https://github.com/quinn-rs/quinn). Each node in a network graph's json file may have a `quic` field, specifying the QUIC
parameters used by that node. All fields are optional and fall back to the Quinn implementation's defaults (documented below), most are defined in its [transport.rs config file](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/config/transport.rs). **Important**: Quinn stack defaults assume a terrestrial communication scenario. For how to configure for deepspace simulation, see [draft-many-tiptop-quic-profile](https://datatracker.ietf.org/doc/draft-many-tiptop-quic-profile/)

Consider the following example in which all parameters are specified:

```json
{
  "initial_rtt_ms": 100000000,
  "maximum_idle_timeout_ms": 100000000000,
  "packet_threshold": 4294967295,
  "mtu_discovery": false,
  "initial_mtu": 1450,
  "pad_to_mtu": false,
  "maximize_send_and_receive_windows": true,
  "ack_frequency_config": {
    "max_ack_delay_ms": 18446744073709551615,
    "ack_eliciting_threshold": 10
  },
  "congestion_controller": "no_cc",
  "initial_congestion_window_packets": 200000
}
```

Here's the meaning of the different parameters:

- `initial_rtt_ms`: The initial Round Trip Time (RTT) of the QUIC connection in milliseconds
  (used before an actual RTT sample is available). For delay-tolerant networking, set this slightly
  higher than the expected real RTT to avoid unnecessary packet retransmissions. Defaults to 333 milliseconds.
- `maximum_idle_timeout_ms`: The maximum idle timeout of the QUIC connection in milliseconds.
  For continuous information exchange, use a small value to detect connection loss quickly. For
  delay-tolerant networking, use a very high value to prevent connection loss due to unexpected
  delays. Defaults to `30000` (30 seconds). Idle timeout is disabled when both endpoints omit this transport parameter or specify a value of 0.
- `maximum_outgoing_bytes_per_second`: The outbound rate limit (in bytes per second) for each connection. Defaults to no
  rate limiting other than what the congestion controller imposes.
- `packet_threshold`: Maximum reordering in packet numbers before considering a packet lost.
  Should not be less than 3, as per RFC5681. Defaults to `3`.
- `time_threshold`: Maximum time for a packet to be declared lost when a later packet has been acknowledged. See RFC9002 section 6.1.2. It is expressed as an RTT multiplier. Defaults to 9/8
- `mtu_discovery`: Boolean flag to enable or disable MTU discovery. Defaults to `true`.
- `initial_mtu`: The initial value to be used as the maximum UDP payload size before running MTU discovery. Defaults to `1200`.
- `pad_to_mtu`: Boolean flag to add padding up to MTU to make traffic analysis more difficult. Default is `false`.
- `maximize_send_and_receive_windows`: Boolean flag to maximize send and receive windows,
  allowing an unlimited number of unacknowledged in-flight packets. Defaults to `false`.
- `ack_frequency_config`: Configures the ACK Frequency QUIC extension. When omitted, the ACK
  Frequency extension is disabled. Contains the following sub-fields:
  - `max_ack_delay_ms`: The maximum amount of time, in milliseconds, that an endpoint waits
  before sending an ACK when the ACK-eliciting threshold hasn't been reached [default for max_ack_delay_ms: 25]. Setting this to a high
  value is useful in combination with a high ACK-eliciting threshold to decrease bandwidth usage. When omitted, the
    peer's original `max_ack_delay` will be used, as obtained from its transport parameters.
  - `ack_eliciting_threshold`: The number of ACK-eliciting packets an endpoint may receive
    without immediately sending an ACK. A high value is useful when expecting long streams of
    information from the server without sending anything back from the client. Defaults to `1`.
- `congestion_controller`: The congestion control algorithm to use.
  Currently supported options: new_reno, cubic, ecn_reno, no_cc. Defaults to `cubic`.
- `initial_congestion_window_packets`: The initial congestion window is set to this value
  times the base datagram size (1200 bytes). The default depends on the congestion control
  algorithm. For `no_cc`, the default is effectively unlimited. For other algorithms, the default is
  a value suitable for terrestrial communication.

### Links

Links are point to point and uni-directional, so two entries are necessary to describe a bidirectional link.
Each link is defined with the following properties:

- `id` (required): a unique identifier string. The suggested id is the name of the two nodes connected by this link with a '-' in between.
- `source` (required): The source IP address of the uni-directional link. This must correspond to a defined address on one of the nodes.
- `target` (required): The destination IP address of the uni-directional link. This must correspond to a defined address on one of the nodes.
- `delay_ms` (required): The delay of the link in milliseconds (i.e. time it takes for a packet
  to arrive to the next hop).
- `bandwidth_bps` (required): The bandwidth of the link in bits per second.
- `extra_delay_ms`: The additional delay of the link in milliseconds, applied randomly
  according to `extra_delay_ratio`. Default is 0. This is similar to [tc netem delay parameter](https://man7.org/linux/man-pages/man8/tc-netem.8.html).
- `extra_delay_ratio`: The ratio of packets that will have an extra delay applied, used to
  artificially introduce packet reordering (the value must be between 0 and 1). Default is 0. This is similar to [tc netem reorder parameter](https://man7.org/linux/man-pages/man8/tc-netem.8.html).
- `congestion_event_ratio`: The ratio of packets that will be marked with a CE ECN codepoint
  (the value must be between 0 and 1). Default is 0.

## Network events configuration

Network events are used to bring links up and down, nodes up and down and clearing node buffer memory at different times of the simulation (e.g. to
simulate an orbiter being unreachable at specific intervals), defined in a JSON file. The format is fairly self-documenting,
as you can see in [events.json](test-data/earth-mars/events.json). If no link up/down events are necessary, specify an empty events file like [events.json](test-data/events-empty.json)

### Meta Information

The top JSON object has a property "type" which must be set to "NetworkEvents" to identify a network events configuration file. It also contains an array of "events", as described below.

### Events

Each event is defined with the following properties:

- `relative_time_ms` (required): The time (in ms) at which the event is happening, relative to the start of the simulation.
- `link` (required, unless `node` is provided):
   - `id` (required): the identifier of the link. This must correspond to a link id in the topology file.
   - `status` (required): the target state of the link at the time of the event. Possible values are "up" or "down".
- `node` (required, unless `link` is provided):
   - `id` (required): the identifier of the node. This must correspond to a node id in the topology file.
   - `status` (optional): the target state of the node at the time of the event. Possible values are "up" or "down".
   - `clear_buffer` (optional): if set to `true`, it will wipe all packets that have been received by the node and have not yet been sent.
   		- both `status` and `clear_buffer` can be defined in the same event.

Note that it is planned to support more types of events such as modifying properties of links (delays, bandwidth, etc).

## Traffic patterns configuration

Simulated traffic patterns are specified through a JSON file. See for instance [request-response.traffic.json](test-data/earth-mars/request-response.traffic.json).

The top JSON object has a single `traffic_patterns` property, which is an array. Currently the following item types are supported:

#### `udp_one_direction`

Sends UDP traffic in a single direction from a source node to a target node, at a configurable interval. The following properties are available:

- `type` (required): must be set to `udp_one_direction`
- `client` (required): the socket address (IP and port) of the sender (we use the name `client` for consistency with other traffic patterns). Must correspond to an address defined in the network graph. If the port is omitted, it will default to `8080`.
- `server` (required): the socket address (IP and port) of the receiver (we use the name `server` for consistency with other traffic patterns). Must correspond to an address defined in the network graph.  If the port is omitted, it will default to `8080`.
- `start_at_ms`: the simulation time (in ms) at which this traffic should start [default: 0].
- `payload_bytes` (required): the size of the payload, which will potentially be split across multiple UDP packets [default: 10 KiB].
- `send_interval_ms` (required): the interval at which the payload should be sent [default: 10000 (10 seconds)].
- `duration_ms`: the duration of the run, after which we will stop sending packets [default: 600000 (10 minutes)].

#### `udp_ping`

Sends ping packets from a client node to a server node. Upon receiving such packets, the server node sends a reply packet back to the client. This is mostly useful to check connectivity over time, for debugging. The following properties are available:

- `type` (required): must be set to `udp_ping`
- `client` (required): the socket address (IP and port) of the node used as a client. Must correspond to an address defined in the network graph.  If the port is omitted, it will default to `8080`.
- `server` (required): the socket address (IP and port) of the node used as a server. Must correspond to an address defined in the network graph.  If the port is omitted, it will default to `8080`.
- `start_at_ms`: the simulation time (in ms) at which this traffic should start [default: 0].
- `duration_ms` (required): the duration of the run, after which we will stop sending pings and listening to their responses.
- `interval_ms` (required): the interval at which ping packets will be sent
- `deadline_ms`: the deadline between sending a ping and receiving a reply (after which the ping itself or its reply are considered lost) [default: 10_000].

#### `quic_request_response`

Issues HTTP-like requests over QUIC from a client node to a server node. The following properties are available:

- `type` (required): must be set to `quic_request_response`
- `client` (required): the socket address (IP and port) of the node used as a client. Must correspond to an address defined in the network graph.  If the port is omitted, it will default to `8080`.
- `server` (required): the socket address (IP and port) of the node used as a server. Must correspond to an address defined in the network graph.  If the port is omitted, it will default to `8080`.
- `start_at_ms`: the simulation time (in ms) at which this traffic should start [default: 0].
- `requests`: the number of requests that should be made [default: 10]. Requests are sent sequentially, so each new request is sent when the response of the previous one is received.
- `concurrent_connections`: the number of concurrent connections used when making the requests [default: 1]. If set to > 1, then requests are sent in parallel on those connections.
- `concurrent_streams_per_connection`: the number of concurrent streams per connection used when making the requests [default: 1]. If set to > 1, then requests are sent in parallel on those streams.
- `response_size_bytes`: the size of each response, in bytes [default: 1024]. The response is synthesized by adding "Lorem ipsum" strings up to the size.
- `request_interval_ms`: the number of milliseconds to wait between receiving a request's response and sending the next request (useful for checking if the connection gets terminated due to being idle) [default: 0]. When multiple connections are used, this interval is applied per connection (e.g., if two connections are active, two requests will be sent in parallel, then each connection will independently wait for the interval to elapse). If set to something other than `0`, requires that `concurrent_streams_per_connection` is `1`.

#### `quic_fec_transfer`

Transfers a file from a server node (e.g. a spacecraft) to a client node (e.g. a ground station) using **QUIC datagrams protected by forward error correction (FEC)**, with the reliable QUIC stream as a fallback. The file is cut into blocks of `k` source packets; each block gets `r` repair packets; blocks can be interleaved on the wire so that a burst of lost packets is spread across several blocks.

How it works:

1. The client opens a bidirectional stream; the server answers with the transfer parameters.
2. The server sends all source and repair symbols as unreliable QUIC datagrams (in interleaved order), then marks the end of the transmission on the stream.
3. The client decodes each block as soon as any `k` of its symbols have arrived (all codecs are systematic, so an undamaged block needs no decoding).
4. Once the sender is done and datagrams have stopped arriving for `nack_idle_ms`, the client sends one NACK for the blocks that could not be decoded. The server resends exactly the missing source symbols (the minimum, for MDS codes) over the reliable stream.
5. When every block is decoded and verified against the expected file contents, the client closes the connection. That instant is the completion time, reported in the `FEC_RESULT` line of the output (machine readable `key=value` pairs).

Properties:

- `type` (required): must be set to `quic_fec_transfer`
- `client` (required): the socket address of the receiver. Must correspond to an address defined in the network graph. If the port is omitted, it will default to `8080`.
- `server` (required): the socket address of the sender. If the port is omitted, it will default to `8080`.
- `start_at_ms`: the simulation time (in ms) at which this traffic should start [default: 0].
- `file_size_bytes`: the size of the file [default: 10485760 (10 MiB)]. Its contents are the same "Lorem ipsum" pattern used by `quic_request_response`.
- `fec` (required): an object with the following properties:
  - `k` (required): source packets per block.
  - `r` (required): repair packets per block. `0` disables FEC (every loss is recovered through the NACK fallback).
  - `interleave_depth`: number of consecutive blocks whose packets are interleaved [default: 1, no interleaving]. A burst of up to `interleave_depth * r` consecutive lost datagrams can be repaired without retransmission.
  - `codec`: `reed_solomon` (default; MDS, any `k` of `k + r` symbols recover the block, requires `k + r <= 256`) or `xor` (a single parity symbol, `r` must be `1`).
  - `symbol_size`: payload bytes per datagram [default: the largest that fits in the connection's maximum datagram size, 1152 bytes with the default 1200 byte MTU].
  - `nack_idle_ms`: how long the client waits without receiving datagrams, after the end of the transmission, before sending the NACK [default: 100]. Only used by the client.

Notes for realistic experiments:

- Datagrams can overtake the stream header, because Quinn gives datagrams priority when filling packets. The client keeps reading datagrams meanwhile, but Quinn's receive buffer is bounded and drops the oldest datagrams when full. Raise `datagram_receive_buffer_bytes` in the nodes' `quic` config (see [test-data/earth-moon-fec](test-data/earth-moon-fec)) to avoid mistaking buffer overflows for packet loss.
- Without congestion control or a rate limit, Quinn hands the whole file to the node's egress buffer at once. To model a radio-limited sender, and for a `clear_buffer` outage event to wipe only what was sent during the outage, set `maximum_outgoing_bytes_per_second` slightly below the link's rate.
- Random loss is configured per node with `packet_loss_ratio`. Changing the loss ratio through network events is not supported by the workbench, so model a blackout with a link `down` event, a `clear_buffer` node event just before the link comes `up` again (otherwise packets are only delayed, not lost).

## Command line arguments

The tool is self-documenting, so running it with `--help` will show up-to-date information about
command line arguments.

- `cargo run --release -- --help` shows available commands and options. The main ones are:
  - `simulate`: run a simulation with traffic patterns from a JSON configuration file (see below for details)
  - `debug`: additional commands for debugging the workbench

- `cargo run --release -- simulate --help` shows arguments for the simulation.
   - `--traffic <TRAFFIC>`: Path to the JSON file containing the traffic specification [default: traffic.json (only if the file is present, otherwise we will attempt to infer a traffic pattern consisting of a single `quic_request_response`)]
   - `--network-graph <NETWORK_GRAPH>`:
          Path to the JSON file containing the network graph [default: topology.json]
   - `--network-events <NETWORK_EVENTS>`:
          Path to the JSON file containing the network events [default: events.json (only if the file is present, otherwise the simulation runs as if the `--no-network-events` flag had been passed)]
   - `--no-network-events`:
          Run the simulation without loading any network events file (mutually exclusive with `--network-events`)
   - `--disable-time-warping`: Disables time-warping (making the simulation use real-world delays)
   - `--non-deterministic`:
          Whether the run should be non-deterministic, i.e. using a non-constant seed for the random number generators
   - `--quinn-rng-seed <QUINN_RNG_SEED>`:
          A number. Quinn's random seed, which you can control to generate deterministic results (Quinn uses randomness internally) [default: 0]
   - `--network-rng-seed <NETWORK_RNG_SEED>`:
          A number. The random seed used for the simulated network (governing packet loss, duplication and reordering) [default: 42]

## Forwarding

When a node receives a packet that should be forwarded, routing happens as follows: if the node's buffer does not have enough capacity, drop the packet; otherwise, enqueue the packet so it gets sent through the first link that becomes available. Here are some notes to clarify the details:

1. Links handle outgoing packets in a FIFO manner.
2. A link is considered available when it is both up and has enough bandwidth to send a given packet.
3. The outgoing link is not chosen when the packet is received by the node, but when the packet can actually get sent to the next hop (i.e., when a suitable link is found which is up and has enough bandwidth for sending).
4. When multiple links are available at the same time, the cheapest one gets to send the packet (according to the link's `cost` field in the configured network topology).

A side-effect of the simulator's forwarding mechanism is that the packets are forwarded to the next possible link when the first link is saturated. When such a link is considered unavailable (not enough bandwidth), if a second link is available towards the same destination, the packet will be forwarded through it instead of the saturated one.

## Inspecting packet captures with Wireshark

The simulation generates packet capture files for the client and server nodes. The file name for each capture follows the pattern `<node>.pcap`. Opening the file with Wireshark should Just Work, since the encryption keys are included in it.

Note: upon inspecting packet captures, you might notice that a connection close packet from the server is not received by the client. That is expected, because the client initiates the connection close and does not wait until the server responds. Hence, the simulation finishes before the server's response actually arrives to the client.

## Validation

Simulating an IP network is complex, so we need to ensure the implementation is actually sound. For
that purpose, the simulator records events to a so-called _replay log_, which can be used to
independently replay the network traffic and verify that all network invariants were satisfied. We
automatically run our verifier after every simulation and raise an error if applicable.

At the time of this writing, we are validating the following properties of the network:

- Packets are only duplicated when a link injects a randomized duplication (see
  `link.packet_duplication_ratio` above)
- When packets are transmitted, they must travel through a link to which both the source and the
  target nodes are connected
- Packets are never transmitted through a link that is known to be offline at that moment
- Packets are lost if the link goes down during transmission (after the packet was sent, but before
  it arrives)
- Packets are received only after enough time passes since they were sent (taking the link's latency
  into account and random delays injected through `link.extra_delay_ms`)
- Packets are lost if they arrive at a node when it is down
- Packets are never sent from a node while it is down
- Packets are dropped from the node's buffer upon a "clear buffer" event
- Nodes never exceed their configured buffer size
- Links never exceed their configured bandwidth

### Acknowledgements

With special thanks to Marc Blanchet ([Viagénie inc.](https://www.viagenie.ca/)) for funding this
work.
