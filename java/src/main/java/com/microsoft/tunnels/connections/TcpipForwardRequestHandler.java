// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package com.microsoft.tunnels.connections;

import java.net.BindException;
import java.net.InetAddress;
import java.util.Objects;
import java.util.function.IntUnaryOperator;

import org.apache.sshd.common.SshConstants;
import org.apache.sshd.common.forward.Forwarder;
import org.apache.sshd.common.session.ConnectionService;
import org.apache.sshd.common.session.Session;
import org.apache.sshd.common.session.helpers.AbstractConnectionServiceRequestHandler;
import org.apache.sshd.common.util.buffer.Buffer;
import org.apache.sshd.common.util.functors.Int2IntFunction;
import org.apache.sshd.common.util.net.SshdSocketAddress;

/**
 * Handler for &quot;tcpip-forward&quot; global request.
 *
 * <p>
 * Modified from org.apache.sshd.server.global.TcpipForwardRequestHandler to
 * track the requested
 * port since the default implementation only keeps track of the local port.
 * </p>
 *
 * <p>
 * The address in the request is ignored. Ports are always forwarded on the
 * client's configured local forwarding address, which is loopback by default.
 * </p>
 */
class TcpipForwardRequestHandler extends AbstractConnectionServiceRequestHandler {
  public static final String REQUEST = "tcpip-forward";

  /**
   * Default growth factor function used to resize response buffers.
   */
  public static final IntUnaryOperator RESPONSE_BUFFER_GROWTH_FACTOR = Int2IntFunction.add(
      Byte.SIZE);

  public static final TcpipForwardRequestHandler INSTANCE = new TcpipForwardRequestHandler(
      new ForwardedPortsCollection());

  public ForwardedPortsCollection forwardedPorts;

  private final String localForwardingHost;

  public TcpipForwardRequestHandler(ForwardedPortsCollection forwardedPorts) {
    this(forwardedPorts, InetAddress.getLoopbackAddress().getHostAddress());
  }

  /**
   * Creates a handler that forwards ports on the specified local address.
   *
   * @param forwardedPorts collection that tracks forwarded ports.
   * @param localForwardingHost local address on which forwarded ports listen.
   */
  public TcpipForwardRequestHandler(
      ForwardedPortsCollection forwardedPorts, String localForwardingHost) {
    super();
    this.forwardedPorts = forwardedPorts;
    this.localForwardingHost = Objects.requireNonNull(localForwardingHost, "localForwardingHost");
  }

  @Override
  public Result process(
      ConnectionService connectionService, String request, boolean wantReply, Buffer buffer)
      throws Exception {
    if (!REQUEST.equals(request)) {
      return super.process(connectionService, request, wantReply, buffer);
    }
    Forwarder forwarder = Objects.requireNonNull(
        connectionService.getForwarder(), "No TCP/IP forwarder");

    String requestedAddress = buffer.getString();
    int requested = buffer.getInt();
    String address = localForwardingHost;
    if (log.isDebugEnabled() && !address.equals(requestedAddress)) {
      log.debug("Ignoring requested forwarding address {}; using {}", requestedAddress, address);
    }
    int port = requested;
    SshdSocketAddress socketAddress = null;
    SshdSocketAddress bound = null;
    // If the port is in use we will get a bind exception so we increment the port
    // until we succeed or run out of attempts.
    for (int attempt = 0; attempt < 10; attempt++) {
      port = port + attempt;
      socketAddress = new SshdSocketAddress(address, port);
      try {
        bound = forwarder.localPortForwardingRequested(socketAddress);
        break;
      } catch (BindException e) {
        if (log.isDebugEnabled()) {
          log.debug("Caught BindException {} attempting to connect to port {}, "
              + "incrementing port and retrying.", e, port);
        }
        continue;
      }
    }
    // If bound is still null, try wildcard port.
    if (bound == null) {
      port = 0;
      socketAddress = new SshdSocketAddress(address, port);
      bound = forwarder.localPortForwardingRequested(socketAddress);
    }

    if (log.isDebugEnabled()) {
      log.debug("process({})[{}][want-reply-{}] {} => {}",
          connectionService, request, wantReply, socketAddress, bound);
    }

    // If we somehow still failed to bind to a port after multiple tries, reply with
    // failure.
    if (bound == null) {
      return Result.ReplyFailure;
    }

    // Only a request for port zero delegates the choice of tunnel port to us.
    int tunnelPort = requested == 0 ? bound.getPort() : requested;
    forwardedPorts.addPort(new ForwardedPort(bound.getPort(), tunnelPort));
    if (wantReply) {
      Session session = connectionService.getSession();
      buffer = session.createBuffer(SshConstants.SSH_MSG_REQUEST_SUCCESS, Integer.BYTES);
      buffer.putInt(tunnelPort);
      session.writePacket(buffer);
    }
    return Result.Replied;
  }
}
