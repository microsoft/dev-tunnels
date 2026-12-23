// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package tunnels

import (
	"context"
	"errors"
	"net"
	"strconv"
	"strings"
	"testing"
	"time"

	tunnelssh "github.com/microsoft/dev-tunnels/go/tunnels/ssh"
	tunnelstest "github.com/microsoft/dev-tunnels/go/tunnels/test"
)

// A valid SSH public key that the test relay server does not use.
const otherHostPublicKey = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBIe4vk5D6O/c8CM+tI9dtQ" +
	"mW5qRftRg8Ve5TOdatbfASXcVuV5KZmY7+rdNw3KBi3PyP49gSGTh/V6ZfYI8Ohu0="

func newTestRelayAndTunnel(t *testing.T, hostPublicKeys []string) (*tunnelstest.RelayServer, *Tunnel) {
	t.Helper()
	relayServer, err := tunnelstest.NewRelayServer()
	if err != nil {
		t.Fatal(err)
	}
	tunnel := &Tunnel{
		Endpoints: []TunnelEndpoint{
			{
				HostID:         "host1",
				HostPublicKeys: hostPublicKeys,
				TunnelRelayTunnelEndpoint: TunnelRelayTunnelEndpoint{
					ClientRelayURI: strings.Replace(relayServer.URL(), "http://", "ws://", 1),
				},
			},
		},
	}
	return relayServer, tunnel
}

func connectTestClient(ctx context.Context, t *testing.T, tunnel *Tunnel, acceptLocalConn bool) (*Client, error) {
	t.Helper()
	c, err := NewClient(verboseLogger(t), tunnel, acceptLocalConn)
	if err != nil {
		t.Fatal(err)
	}
	return c, c.Connect(ctx, "")
}

func TestConnectSucceedsWhenHostKeyMatches(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	relayServer, tunnel := newTestRelayAndTunnel(t, nil)
	tunnel.Endpoints[0].HostPublicKeys = []string{otherHostPublicKey, relayServer.HostPublicKey()}

	c, err := connectTestClient(ctx, t, tunnel, false)
	if err != nil {
		t.Fatalf("connect failed: %v", err)
	}
	c.Close()
}

func TestConnectFailsWhenHostKeyDoesNotMatch(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_, tunnel := newTestRelayAndTunnel(t, []string{otherHostPublicKey})

	_, err := connectTestClient(ctx, t, tunnel, false)
	if !errors.Is(err, tunnelssh.ErrHostKeyVerificationFailed) {
		t.Fatalf("expected host key verification error, got: %v", err)
	}
}

func TestConnectFailsWhenHostKeysAreEmpty(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_, tunnel := newTestRelayAndTunnel(t, []string{})

	_, err := connectTestClient(ctx, t, tunnel, false)
	if !errors.Is(err, tunnelssh.ErrHostKeyVerificationFailed) {
		t.Fatalf("expected host key verification error, got: %v", err)
	}
}

func TestConnectSucceedsWhenNoHostKeysArePublished(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	_, tunnel := newTestRelayAndTunnel(t, nil)

	c, err := connectTestClient(ctx, t, tunnel, false)
	if err != nil {
		t.Fatalf("connect failed: %v", err)
	}
	c.Close()
}

func TestForwardedPortListensOnLoopbackOnly(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	relayServer, tunnel := newTestRelayAndTunnel(t, nil)
	c, err := connectTestClient(ctx, t, tunnel, true)
	if err != nil {
		t.Fatalf("connect failed: %v", err)
	}
	defer c.Close()

	port := freePort(t)
	if err := relayServer.ForwardPort(ctx, port); err != nil {
		t.Fatalf("forward port failed: %v", err)
	}
	waitForListener(ctx, t, port)

	externalAddress := findReachableNonLoopbackAddress(t)
	if externalAddress == "" {
		t.Skip("no non-loopback address can reach a local listener on this machine")
	}
	if canDial(externalAddress, port) {
		t.Fatalf("forwarded port %d is reachable on non-loopback address %s", port, externalAddress)
	}
}

func TestCloseClosesForwardedPortListeners(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	relayServer, tunnel := newTestRelayAndTunnel(t, nil)
	c, err := connectTestClient(ctx, t, tunnel, true)
	if err != nil {
		t.Fatalf("connect failed: %v", err)
	}

	port := freePort(t)
	if err := relayServer.ForwardPort(ctx, port); err != nil {
		t.Fatalf("forward port failed: %v", err)
	}
	waitForListener(ctx, t, port)

	c.Close()

	if canDial(tunnelssh.DefaultLocalForwardingHostAddress, port) {
		t.Fatalf("forwarded port %d is still listening after Close", port)
	}
}

func freePort(t *testing.T) uint16 {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	return uint16(listener.Addr().(*net.TCPAddr).Port)
}

func waitForListener(ctx context.Context, t *testing.T, port uint16) {
	t.Helper()
	for !canDial(tunnelssh.DefaultLocalForwardingHostAddress, port) {
		select {
		case <-ctx.Done():
			t.Fatal("timed out waiting for the forwarded port listener")
		case <-time.After(10 * time.Millisecond):
		}
	}
}

func canDial(host string, port uint16) bool {
	conn, err := net.DialTimeout("tcp", net.JoinHostPort(host, strconv.Itoa(int(port))), time.Second)
	if err != nil {
		return false
	}
	conn.Close()
	return true
}

// findReachableNonLoopbackAddress returns a non-loopback IPv4 address of this
// machine on which a listener on all interfaces is reachable, or "" if none.
func findReachableNonLoopbackAddress(t *testing.T) string {
	t.Helper()
	probe, err := net.Listen("tcp4", ":0")
	if err != nil {
		t.Fatal(err)
	}
	defer probe.Close()
	go func() {
		for {
			conn, err := probe.Accept()
			if err != nil {
				return
			}
			conn.Close()
		}
	}()
	probePort := uint16(probe.Addr().(*net.TCPAddr).Port)

	addresses, err := net.InterfaceAddrs()
	if err != nil {
		t.Fatal(err)
	}
	for _, address := range addresses {
		ipNet, ok := address.(*net.IPNet)
		if !ok || ipNet.IP.IsLoopback() || ipNet.IP.To4() == nil {
			continue
		}
		if canDial(ipNet.IP.String(), probePort) {
			return ipNet.IP.String()
		}
	}
	return ""
}
