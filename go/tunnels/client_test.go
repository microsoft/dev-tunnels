// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package tunnels

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/microsoft/dev-tunnels/go/tunnels/ssh/messages"

	tunnelstest "github.com/microsoft/dev-tunnels/go/tunnels/test"
)

func verboseLogger(t *testing.T) *log.Logger {
	loggerOutput := io.Discard
	if testing.Verbose() {
		loggerOutput = os.Stdout
	}
	return log.New(loggerOutput, "", log.LstdFlags)
}

func TestSuccessfulConnect(t *testing.T) {
	accessToken := "tunnel access-token"
	relayServer, err := tunnelstest.NewRelayServer(
		tunnelstest.WithAccessToken(accessToken),
	)
	if err != nil {
		t.Fatal(err)
	}

	hostURL := strings.Replace(relayServer.URL(), "http://", "ws://", 1)
	tunnel := Tunnel{
		AccessTokens: map[TunnelAccessScope]string{
			TunnelAccessScopeConnect: accessToken,
		},
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
				TunnelRelayTunnelEndpoint: TunnelRelayTunnelEndpoint{
					ClientRelayURI: hostURL,
				},
			},
		},
	}

	logger := verboseLogger(t)
	done := make(chan error)
	go func() {
		c, err := NewClient(logger, &tunnel, true)
		c.Connect(ctx, "")
		if err != nil {
			done <- fmt.Errorf("connect failed: %v", err)
			return
		}
		if c == nil {
			done <- errors.New("nil connection")
			return
		}
		done <- nil
	}()

	select {
	case err := <-relayServer.Err():
		t.Errorf("relay server error: %v", err)
	case err := <-done:
		if err != nil {
			t.Errorf(err.Error())
		}
	}
}

func TestConnectDoesNotLogAccessToken(t *testing.T) {
	const secret = "secret-token-value"
	accessToken := "tunnel " + secret
	relayServer, err := tunnelstest.NewRelayServer(
		tunnelstest.WithAccessToken(accessToken),
	)
	if err != nil {
		t.Fatal(err)
	}

	hostURL := strings.Replace(relayServer.URL(), "http://", "ws://", 1)
	tunnel := Tunnel{
		AccessTokens: map[TunnelAccessScope]string{
			TunnelAccessScopeConnect: accessToken,
		},
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
				TunnelRelayTunnelEndpoint: TunnelRelayTunnelEndpoint{
					ClientRelayURI: hostURL,
				},
			},
		},
	}

	var logOutput bytes.Buffer
	c, err := NewClient(log.New(&logOutput, "", 0), &tunnel, false)
	if err != nil {
		t.Fatal(err)
	}
	if err := c.Connect(context.Background(), ""); err != nil {
		t.Fatalf("connect failed: %v", err)
	}
	defer c.Close()

	if strings.Contains(logOutput.String(), secret) {
		t.Errorf("log output contains the access token:\n%s", logOutput.String())
	}
	if !strings.Contains(logOutput.String(), "Authorization: Tunnel <token>") {
		t.Errorf("log output does not contain the redacted authorization header:\n%s", logOutput.String())
	}
}

func TestReturnsErrWithInvalidAccessToken(t *testing.T) {
	accessToken := "access-token"
	relayServer, err := tunnelstest.NewRelayServer(
		tunnelstest.WithAccessToken(accessToken),
	)
	if err != nil {
		t.Fatal(err)
	}

	hostURL := strings.Replace(relayServer.URL(), "http://", "ws://", 1)
	tunnel := Tunnel{
		AccessTokens: map[TunnelAccessScope]string{
			TunnelAccessScopeConnect: "invalid-access-token",
		},
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
				TunnelRelayTunnelEndpoint: TunnelRelayTunnelEndpoint{
					ClientRelayURI: hostURL,
				},
			},
		},
	}

	logger := verboseLogger(t)
	c, _ := NewClient(logger, &tunnel, true)
	err = c.Connect(ctx, "")
	if err == nil {
		t.Error("expected error, got nil")
	}
}

func TestReturnsErrWhenTunnelIsNil(t *testing.T) {
	logger := verboseLogger(t)
	_, err := NewClient(logger, nil, true)
	if err == nil {
		t.Error("expected error, got nil")
	}
}

func TestReturnsErrWhenEndpointsAreNil(t *testing.T) {
	logger := verboseLogger(t)
	tunnel := Tunnel{}
	_, err := NewClient(logger, &tunnel, true)
	if err == nil {
		t.Error("expected error, got nil")
	}
}

func TestReturnsErrWhenTunnelEndpointsDontMatchHostID(t *testing.T) {
	tunnel := Tunnel{
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
			},
		},
	}

	logger := verboseLogger(t)
	c, _ := NewClient(logger, &tunnel, true)
	err := c.Connect(ctx, "host2")
	if err == nil {
		t.Error("expected error, got nil")
	}
}

func TestReturnsErrWhenEndpointGroupsContainMultipleHosts(t *testing.T) {
	tunnel := Tunnel{
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
			},
			{
				HostID: "host2",
			},
		},
	}

	logger := verboseLogger(t)
	c, _ := NewClient(logger, &tunnel, true)
	err := c.Connect(ctx, "host1")
	if err == nil {
		t.Error("expected error, got nil")
	}
}

func TestReturnsErrWhenThereAreMoreThanOneEndpoints(t *testing.T) {
	tunnel := Tunnel{
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
			},
			{
				HostID: "host1",
			},
		},
	}

	logger := verboseLogger(t)
	c, _ := NewClient(logger, &tunnel, true)
	err := c.Connect(ctx, "")
	if err == nil {
		t.Error("expected error, got nil")
	}
}

func TestPortForwarding(t *testing.T) {
	addr, err := net.ResolveTCPAddr("tcp", "127.0.0.1:8000")
	if err != nil {
		t.Fatal(fmt.Errorf("failed to listen: %v", err))
	}
	listen, err := net.ListenTCP("tcp", addr)
	if err != nil {
		t.Fatal(fmt.Errorf("failed to listen: %v", err))
	}
	defer listen.Close()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	streamPort := uint16(8001)
	streamData := "stream-data"
	stream := bytes.NewBufferString(streamData)
	pfsChannel := messages.NewPortForwardChannel(1, "127.0.0.1", uint32(streamPort), "", 0)
	relayServer, err := tunnelstest.NewRelayServer(
		tunnelstest.WithForwardedStream(pfsChannel, streamPort, stream),
	)
	if err != nil {
		t.Fatal(err)
	}
	hostURL := strings.Replace(relayServer.URL(), "http://", "ws://", 1)
	tunnel := Tunnel{
		Endpoints: []TunnelEndpoint{
			{
				HostID: "host1",
				TunnelRelayTunnelEndpoint: TunnelRelayTunnelEndpoint{
					ClientRelayURI: hostURL,
				},
			},
		},
	}

	ctx, cancel = context.WithTimeout(ctx, 5*time.Second)
	defer cancel()

	logger := verboseLogger(t)
	done := make(chan error)
	go func() {
		c, err := NewClient(logger, &tunnel, true)
		c.Connect(ctx, "")
		if err != nil {
			done <- fmt.Errorf("connect failed: %v", err)
			return
		}
		if c == nil {
			done <- errors.New("nil connection")
			return
		}
		if err := relayServer.ForwardPort(ctx, streamPort); err != nil {
			done <- fmt.Errorf("forward port failed: %v", err)
			return
		}
		if err := c.WaitForForwardedPort(ctx, streamPort); err != nil {
			done <- fmt.Errorf("wait for forwarded port failed: %v", err)
			return
		}

		// Test connecting with a listener
		err = c.ConnectListenerToForwardedPort(ctx, listen, streamPort)
		if err != nil {
			done <- fmt.Errorf("connect to forwarded port failed: %v", err)
			return
		}

		// Connect to the listener and and test connecting with the given connection
		conn, err := listen.Accept()
		if err != nil {
			done <- fmt.Errorf("accept connection failed: %v", err)
			return
		}

		err = c.ConnectToForwardedPort(ctx, conn, streamPort)
		if err != nil {
			done <- fmt.Errorf("connect to forwarded port failed: %v", err)
			return
		}

		done <- nil
	}()

	go func() {
		var conn net.Conn
		retries := 0
		for conn == nil && retries < 2 {
			conn, err = net.DialTimeout("tcp", ":8000", 2*time.Second)
			time.Sleep(1 * time.Second)
		}
		if conn == nil {
			done <- errors.New("failed to connect to forwarded port")
		}
		b := make([]byte, len(streamData))
		if _, err := conn.Read(b); err != nil && err != io.EOF {
			done <- fmt.Errorf("reading stream: %w", err)
		}
		if string(b) != streamData {
			done <- fmt.Errorf("stream data is not expected value, got: %s", string(b))
		}
		if _, err := conn.Write([]byte("new-data")); err != nil {
			done <- fmt.Errorf("writing to stream: %w", err)
		}
		done <- nil
	}()

	select {
	case <-ctx.Done():
		t.Fatal("test timed out")
	case err := <-relayServer.Err():
		t.Errorf("relay server error: %v", err)
	case err := <-done:
		if err != nil {
			t.Errorf(err.Error())
		}
	}
}

