// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package com.microsoft.tunnels.connections;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotEquals;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;
import static org.junit.Assume.assumeNotNull;

import java.io.IOException;
import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.NetworkInterface;
import java.net.ServerSocket;
import java.net.Socket;
import java.security.KeyPair;
import java.security.KeyPairGenerator;
import java.security.PublicKey;
import java.time.Duration;
import java.util.Collections;
import java.util.function.BooleanSupplier;

import org.apache.sshd.client.SshClient;
import org.apache.sshd.client.session.ClientSession;
import org.apache.sshd.common.SshConstants;
import org.apache.sshd.common.config.keys.AuthorizedKeyEntry;
import org.apache.sshd.common.config.keys.PublicKeyEntryResolver;
import org.apache.sshd.common.keyprovider.KeyPairProvider;
import org.apache.sshd.common.session.ConnectionService;
import org.apache.sshd.common.util.buffer.Buffer;
import org.apache.sshd.common.util.net.SshdSocketAddress;
import org.apache.sshd.server.SshServer;
import org.apache.sshd.server.forward.AcceptAllForwardingFilter;
import org.apache.sshd.server.forward.ForwardedTcpipFactory;
import org.apache.sshd.server.session.ServerSession;
import org.junit.After;
import org.junit.Before;
import org.junit.Test;

/**
 * Tests host key verification and port forwarding behavior of
 * {@link TunnelRelayTunnelClient} against an in-process SSH server that acts as
 * the tunnel host.
 */
public class TunnelRelayTunnelClientTests {
  private static final Duration timeout = Duration.ofSeconds(10);
  private static final String loopback = InetAddress.getLoopbackAddress().getHostAddress();

  private KeyPair hostKeyPair;
  private SshServer server;
  private SshClient sshClient;

  @Before
  public void setUp() throws Exception {
    hostKeyPair = generateKeyPair();
    server = SshServer.setUpDefaultServer();
    server.setHost(loopback);
    server.setPort(0);
    server.setKeyPairProvider(KeyPairProvider.wrap(hostKeyPair));
    server.setPasswordAuthenticator((username, password, session) -> true);
    server.start();
  }

  @After
  public void tearDown() throws Exception {
    if (sshClient != null) {
      sshClient.stop();
    }
    server.stop(true);
  }

  @Test
  public void encodePublicKeyMatchesSshPublicKeyFormat() throws Exception {
    String encoded = "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBIe4vk5D6O/c8CM+tI9dtQ"
        + "mW5qRftRg8Ve5TOdatbfASXcVuV5KZmY7+rdNw3KBi3PyP49gSGTh/V6ZfYI8Ohu0=";
    PublicKey key = AuthorizedKeyEntry.parseAuthorizedKeyEntry("ecdsa-sha2-nistp256 " + encoded)
        .resolvePublicKey(null, PublicKeyEntryResolver.IGNORING);

    assertEquals(encoded, TunnelHostKeyVerifier.encodePublicKey(key));
  }

  @Test
  public void connectSucceedsWhenHostKeyMatches() throws Exception {
    String[] hostPublicKeys = {
        TunnelHostKeyVerifier.encodePublicKey(generateKeyPair().getPublic()),
        TunnelHostKeyVerifier.encodePublicKey(hostKeyPair.getPublic()),
    };

    ClientSession session = connect(new TunnelRelayTunnelClient(), hostPublicKeys);

    assertTrue(session.isAuthenticated());
  }

  @Test
  public void connectFailsWhenHostKeyDoesNotMatch() throws Exception {
    String[] hostPublicKeys = {
        TunnelHostKeyVerifier.encodePublicKey(generateKeyPair().getPublic()),
    };

    try {
      connect(new TunnelRelayTunnelClient(), hostPublicKeys);
      fail("Expected the connection to fail host key verification.");
    } catch (IOException e) {
      // Expected.
    }
  }

  @Test
  public void connectFailsWhenHostKeysAreEmpty() throws Exception {
    try {
      connect(new TunnelRelayTunnelClient(), new String[0]);
      fail("Expected the connection to fail host key verification.");
    } catch (IOException e) {
      // Expected.
    }
  }

  @Test
  public void connectSucceedsWhenNoHostKeysArePublished() throws Exception {
    ClientSession session = connect(new TunnelRelayTunnelClient(), null);

    assertTrue(session.isAuthenticated());
  }

  @Test
  public void forwardedPortListensOnLoopbackWhenHostRequestsWildcard() throws Exception {
    TunnelRelayTunnelClient tunnelClient = new TunnelRelayTunnelClient();
    ClientSession session = connect(tunnelClient, null);
    int remotePort = findFreePort();

    sendGlobalRequest("tcpip-forward", "0.0.0.0", remotePort);
    waitFor(() -> tunnelClient.getForwardedPorts().size() == 1);

    ForwardedPort forwardedPort = tunnelClient.getForwardedPorts().get(0);
    assertEquals(remotePort, forwardedPort.getRemotePort());
    int localPort = forwardedPort.getLocalPort();
    assertTrue(canConnect(InetAddress.getLoopbackAddress(), localPort));

    InetAddress externalAddress = findNonLoopbackAddress();
    assumeNotNull(externalAddress);
    assertFalse(canConnect(externalAddress, localPort));
  }

  @Test
  public void cancelRemovesListenerWhenLocalPortDiffersFromRemotePort() throws Exception {
    TunnelRelayTunnelClient tunnelClient = new TunnelRelayTunnelClient();
    connect(tunnelClient, null);
    int localPort;
    try (ServerSocket occupied = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
      int remotePort = occupied.getLocalPort();
      int replyPort = sendGlobalRequest("tcpip-forward", "0.0.0.0", remotePort).getInt();
      waitFor(() -> tunnelClient.getForwardedPorts().size() == 1);

      localPort = tunnelClient.getForwardedPorts().get(0).getLocalPort();
      assertEquals(remotePort, replyPort);
      assertNotEquals(remotePort, localPort);
      assertTrue(canConnect(InetAddress.getLoopbackAddress(), localPort));

      sendGlobalRequest("cancel-tcpip-forward", "0.0.0.0", replyPort);
    }
    waitFor(() -> tunnelClient.getForwardedPorts().isEmpty());

    assertTrue(tunnelClient.getForwardedPorts().isEmpty());
    assertFalse(canConnect(InetAddress.getLoopbackAddress(), localPort));
  }

  @Test
  public void cancelUsesAllocatedPortForZeroRequest() throws Exception {
    TunnelRelayTunnelClient client = new TunnelRelayTunnelClient();
    connect(client, null);
    int port = sendGlobalRequest("tcpip-forward", loopback, 0).getInt();
    assertTrue(port > 0);
    waitFor(() -> client.getForwardedPorts().size() == 1);
    assertEquals(port, client.getForwardedPorts().get(0).getLocalPort());
    sendGlobalRequest("cancel-tcpip-forward", loopback, port);
    waitFor(() -> client.getForwardedPorts().isEmpty());
    assertFalse(canConnect(InetAddress.getLoopbackAddress(), port));
  }

  @Test
  public void remappedListenerForwardsDataToRequestedPort() throws Exception {
    server.setChannelFactories(Collections.singletonList(ForwardedTcpipFactory.INSTANCE));
    server.setForwardingFilter(AcceptAllForwardingFilter.INSTANCE);
    TunnelRelayTunnelClient client = new TunnelRelayTunnelClient();
    connect(client, null);
    ServerSession host = (ServerSession) server.getActiveSessions().get(0);
    var forwarder = host.getService(ConnectionService.class).getForwarder();
    try (ServerSocket target = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
      target.setSoTimeout((int) timeout.toMillis());
      var address = new SshdSocketAddress(loopback, target.getLocalPort());
      forwarder.startRemotePortForwarding(address, address);
      waitFor(() -> client.getForwardedPorts().size() == 1);
      int localPort = client.getForwardedPorts().get(0).getLocalPort();
      assertNotEquals(target.getLocalPort(), localPort);
      try (Socket socket = new Socket(loopback, localPort);
          Socket peer = target.accept()) {
        socket.setSoTimeout((int) timeout.toMillis());
        peer.setSoTimeout((int) timeout.toMillis());
        socket.getOutputStream().write(42);
        assertEquals(42, peer.getInputStream().read());
        peer.getOutputStream().write(43);
        assertEquals(43, socket.getInputStream().read());
      }
      forwarder.stopRemotePortForwarding(address);
      waitFor(() -> client.getForwardedPorts().isEmpty());
      assertFalse(canConnect(InetAddress.getLoopbackAddress(), localPort));
    }
  }

  @Test
  public void localForwardingFilterAllowsOnlyConfiguredAddress() {
    LocalForwardingFilter filter = new LocalForwardingFilter(loopback);

    assertTrue(filter.canListen(new SshdSocketAddress(loopback, 8080), null));
    assertFalse(filter.canListen(new SshdSocketAddress("0.0.0.0", 8080), null));
  }

  private ClientSession connect(TunnelRelayTunnelClient tunnelClient, String[] hostPublicKeys)
      throws IOException {
    sshClient = SshClient.setUpDefaultClient();
    tunnelClient.configureSshClient(sshClient, hostPublicKeys);
    sshClient.start();

    ClientSession session = sshClient.connect("tunnel", loopback, server.getPort())
        .verify(timeout)
        .getSession();
    session.addPasswordIdentity("password");
    session.auth().verify(timeout);
    return session;
  }

  private Buffer sendGlobalRequest(String request, String address, int port) throws IOException {
    ServerSession serverSession = (ServerSession) server.getActiveSessions().get(0);
    Buffer buffer = serverSession.createBuffer(SshConstants.SSH_MSG_GLOBAL_REQUEST);
    buffer.putString(request);
    buffer.putBoolean(true);
    buffer.putString(address);
    buffer.putInt(port);
    Buffer reply = serverSession.request(request, buffer, timeout);
    if (reply == null) {
      fail("The " + request + " request failed.");
    }
    return reply;
  }

  private static void waitFor(BooleanSupplier condition) throws InterruptedException {
    long deadline = System.nanoTime() + timeout.toNanos();
    while (!condition.getAsBoolean()) {
      if (System.nanoTime() > deadline) {
        fail("Timed out waiting for the condition.");
      }
      Thread.sleep(10);
    }
  }

  private static boolean canConnect(InetAddress address, int port) {
    try (Socket socket = new Socket()) {
      socket.connect(new InetSocketAddress(address, port), 1000);
      return true;
    } catch (IOException e) {
      return false;
    }
  }

  /**
   * Finds a non-loopback IPv4 address of this machine on which a listener on
   * the wildcard address is reachable, or null if there is none.
   */
  private static InetAddress findNonLoopbackAddress() throws IOException {
    try (ServerSocket probe = new ServerSocket(0, 1, new InetSocketAddress(0).getAddress())) {
      for (NetworkInterface networkInterface
          : Collections.list(NetworkInterface.getNetworkInterfaces())) {
        if (!networkInterface.isUp() || networkInterface.isLoopback()) {
          continue;
        }
        for (InetAddress address : Collections.list(networkInterface.getInetAddresses())) {
          if (address instanceof Inet4Address
              && !address.isLoopbackAddress()
              && canConnect(address, probe.getLocalPort())) {
            return address;
          }
        }
      }
    }
    return null;
  }

  private static KeyPair generateKeyPair() throws Exception {
    KeyPairGenerator generator = KeyPairGenerator.getInstance("EC");
    generator.initialize(256);
    return generator.generateKeyPair();
  }

  private static int findFreePort() throws IOException {
    try (ServerSocket socket = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
      return socket.getLocalPort();
    }
  }
}
