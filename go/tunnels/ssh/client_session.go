// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package tunnelssh

import (
	"bytes"
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"log"
	"math"
	"net"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/microsoft/dev-tunnels/go/tunnels/ssh/messages"
	"golang.org/x/crypto/ssh"
)

type portForwardingManager interface {
	Add(port uint16)
}

// DefaultLocalForwardingHostAddress is the local address on which forwarded
// ports listen unless SetLocalForwardingHostAddress sets a different address.
const DefaultLocalForwardingHostAddress = "127.0.0.1"

// ErrHostKeyVerificationFailed is returned when the host's SSH public key does
// not match any of the host public keys published for the tunnel endpoint.
var ErrHostKeyVerificationFailed = errors.New("host public key verification failed")

type ClientSSHSession struct {
	*SSHSession
	pf                         portForwardingManager
	listenersMu                sync.Mutex
	listeners                  []net.Listener
	listenersClosed            bool
	channels                   uint32
	acceptLocalConn            bool
	forwardedPorts             map[uint16]uint16
	hostPublicKeys             []string
	localForwardingHostAddress string
}

func NewClientSSHSession(socket net.Conn, pf portForwardingManager, acceptLocalConn bool, logger *log.Logger) *ClientSSHSession {
	return &ClientSSHSession{
		SSHSession: &SSHSession{
			socket: socket,
			logger: logger,
		},
		pf:                         pf,
		acceptLocalConn:            acceptLocalConn,
		listeners:                  make([]net.Listener, 0),
		forwardedPorts:             make(map[uint16]uint16),
		localForwardingHostAddress: DefaultLocalForwardingHostAddress,
	}
}

// SetHostPublicKeys sets the host public keys published for the tunnel
// endpoint. Connect verifies the host's SSH key against these keys. Call this
// before Connect.
func (s *ClientSSHSession) SetHostPublicKeys(hostPublicKeys []string) {
	s.hostPublicKeys = hostPublicKeys
}

// SetLocalForwardingHostAddress sets the local address on which forwarded
// ports listen. The default is DefaultLocalForwardingHostAddress (loopback).
// Set a different address, such as "0.0.0.0", only if other machines must
// reach the forwarded ports. Call this before Connect.
func (s *ClientSSHSession) SetLocalForwardingHostAddress(address string) {
	s.localForwardingHostAddress = address
}

func (s *ClientSSHSession) Connect(ctx context.Context) error {
	clientConfig := ssh.ClientConfig{
		// For now, the client is allowed to skip SSH authentication;
		// they must have a valid tunnel access token already to get this far.
		User:    "tunnel",
		Timeout: 10 * time.Second,

		HostKeyCallback: s.verifyHostKey,
	}

	sshClientConn, chans, reqs, err := ssh.NewClientConn(s.socket, "", &clientConfig)
	if err != nil {
		return fmt.Errorf("error creating ssh client connection: %w", err)
	}
	s.conn = sshClientConn
	go s.handleGlobalRequests(reqs)

	sshClient := ssh.NewClient(sshClientConn, chans, nil)
	s.Session, err = sshClient.NewSession()
	if err != nil {
		return fmt.Errorf("error creating ssh client session: %w", err)
	}

	s.reader, err = s.Session.StdoutPipe()
	if err != nil {
		return fmt.Errorf("error creating ssh session reader: %w", err)
	}

	s.writer, err = s.Session.StdinPipe()
	if err != nil {
		return fmt.Errorf("error creating ssh session writer: %w", err)
	}

	return nil
}

// verifyHostKey verifies the host's SSH public key against the host public keys
// published for the tunnel endpoint. The behavior matches the C# and TypeScript
// clients: verification is skipped only when no keys are provided (nil).
func (s *ClientSSHSession) verifyHostKey(hostname string, remote net.Addr, key ssh.PublicKey) error {
	hostKey := base64.StdEncoding.EncodeToString(key.Marshal())

	if s.hostPublicKeys == nil {
		s.logger.Printf("Host identity could not be verified because no public keys were provided.")
		s.logger.Printf("Host key: %s", hostKey)
		return nil
	}

	for _, publicKey := range s.hostPublicKeys {
		if publicKey == hostKey {
			s.logger.Printf("Verified host identity with public key %s", hostKey)
			return nil
		}
	}

	s.logger.Printf("Host public key verification failed.")
	s.logger.Printf("Host key: %s", hostKey)
	s.logger.Printf("Expected key(s): %s", strings.Join(s.hostPublicKeys, ", "))
	return ErrHostKeyVerificationFailed
}

func (s *ClientSSHSession) handleGlobalRequests(incoming <-chan *ssh.Request) {
	for r := range incoming {
		switch r.Type {
		case messages.PortForwardRequestType:
			s.handlePortForwardRequest(r)
		default:
			// This handles keepalive messages and matches
			// the behaviour of OpenSSH.
			r.Reply(false, nil)
		}
	}
}

func (s *ClientSSHSession) handlePortForwardRequest(r *ssh.Request) {
	req := new(messages.PortForwardRequest)
	buf := bytes.NewReader(r.Payload)
	if err := req.Unmarshal(buf); err != nil {
		s.logger.Printf(fmt.Sprintf("error unmarshalling port forward request: %s", err))
		r.Reply(false, nil)
		return
	}

	s.pf.Add(uint16(req.Port()))
	if s.acceptLocalConn {
		go s.forwardPort(context.Background(), uint16(req.Port()))
	}

	reply := messages.NewPortForwardSuccess(req.Port())
	b, err := reply.Marshal()
	if err != nil {
		s.logger.Printf(fmt.Sprintf("error marshaling port forward success response: %s", err))
		r.Reply(false, nil)
		return
	}

	r.Reply(true, b)
}

func (s *ClientSSHSession) OpenChannel(ctx context.Context, channelType string, data []byte) (ssh.Channel, error) {
	channel, reqs, err := s.conn.OpenChannel(channelType, data)
	if err != nil {
		return nil, fmt.Errorf("failed to open channel: %w", err)
	}
	go ssh.DiscardRequests(reqs)

	return channel, nil
}

func (s *ClientSSHSession) forwardPort(ctx context.Context, port uint16) error {
	var listener net.Listener

	var i uint16 = 0
	for i < 10 {
		portNum := port + i
		innerListener, err := s.listen(portNum)
		if err == nil {
			listener = innerListener
			break
		}
		i++
	}
	if listener == nil {
		innerListener, err := s.listen(0)
		if err != nil {
			return fmt.Errorf("error creating listener: %w", err)
		}
		listener = innerListener
	}

	// Track the listener now, so that Close closes it even if it never accepts a connection.
	s.listenersMu.Lock()
	if s.listenersClosed {
		s.listenersMu.Unlock()
		return listener.Close()
	}
	s.listeners = append(s.listeners, listener)
	s.listenersMu.Unlock()
	addressSlice := strings.Split(listener.Addr().String(), ":")
	portNum, err := strconv.ParseUint(addressSlice[len(addressSlice)-1], 10, 16)
	if err != nil {
		return fmt.Errorf("error getting port number: %w", err)
	}
	if portNum > 0 && portNum <= math.MaxUint16 {
		s.forwardedPorts[port] = uint16(portNum)
	} else {
		return fmt.Errorf("port number %d is out of bounds", portNum)
	}

	errc := make(chan error, 1)
	sendError := func(err error) {
		// Use non-blocking send, to avoid goroutines getting
		// stuck in case of concurrent or sequential errors.
		select {
		case errc <- err:
		default:
		}
	}

	s.logger.Printf("Client connected at %v to host port %v", listener.Addr(), port)

	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				sendError(err)
				return
			}

			go func() {
				if err := s.handleConnection(ctx, conn, port); err != nil {
					sendError(err)
				}
			}()
		}
	}()

	return awaitError(ctx, errc)
}

// listen listens on the local forwarding host address and the specified port.
func (s *ClientSSHSession) listen(port uint16) (net.Listener, error) {
	return net.Listen("tcp", net.JoinHostPort(s.localForwardingHostAddress, strconv.Itoa(int(port))))
}

func (s *ClientSSHSession) handleConnection(ctx context.Context, conn io.ReadWriteCloser, port uint16) (err error) {
	defer safeClose(conn, &err)

	channel, err := s.openStreamingChannel(ctx, port)
	if err != nil {
		return fmt.Errorf("failed to open streaming channel: %w", err)
	}

	// Ideally we would call safeClose again, but (*ssh.channel).Close
	// appears to have a bug that causes it return io.EOF spuriously
	// if its peer closed first; see github.com/golang/go/issues/38115.
	defer func() {
		closeErr := channel.Close()
		if err == nil && closeErr != io.EOF {
			err = closeErr
		}
	}()

	errs := make(chan error, 2)
	copyConn := func(w io.Writer, r io.Reader) {
		_, err := io.Copy(w, r)
		errs <- err
	}

	go copyConn(conn, channel)
	go copyConn(channel, conn)

	// Wait until context is cancelled or both copies are done.
	// Discard errors from io.Copy; they should not cause (e.g.) failures.
	for i := 0; ; {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-errs:
			i++
			if i == 2 {
				return nil
			}
		}
	}
}

func (s *ClientSSHSession) NextChannelID() uint32 {
	return atomic.AddUint32(&s.channels, 1)
}

func (s *ClientSSHSession) openStreamingChannel(ctx context.Context, port uint16) (ssh.Channel, error) {
	portForwardChannel := messages.NewPortForwardChannel(
		s.NextChannelID(),
		"127.0.0.1",
		uint32(port),
		"",
		0,
	)
	data, err := portForwardChannel.Marshal()
	if err != nil {
		return nil, fmt.Errorf("failed to marshal port forward channel open message: %w", err)
	}

	channel, err := s.OpenChannel(ctx, portForwardChannel.Type(), data)
	if err != nil {
		return nil, fmt.Errorf("failed to open port forward channel: %w", err)
	}

	return channel, nil
}

func (s *ClientSSHSession) Close() error {
	if s.Session != nil {
		s.Session.Close()
	}
	if s.conn != nil {
		s.conn.Close()
	}
	if s.socket != nil {
		s.socket.Close()
	}
	s.listenersMu.Lock()
	s.listenersClosed = true
	for _, listener := range s.listeners {
		listener.Close()
	}
	s.listenersMu.Unlock()
	return nil
}
