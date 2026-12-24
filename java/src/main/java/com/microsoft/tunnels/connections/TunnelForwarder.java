// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package com.microsoft.tunnels.connections;

import java.net.InetSocketAddress;
import org.apache.sshd.common.Factory;
import org.apache.sshd.common.forward.DefaultForwarder;
import org.apache.sshd.common.forward.LocalForwardingEntry;
import org.apache.sshd.common.forward.TcpipClientChannel;
import org.apache.sshd.common.io.IoAcceptor;
import org.apache.sshd.common.io.IoHandler;
import org.apache.sshd.common.io.IoSession;
import org.apache.sshd.common.session.ConnectionService;
import org.apache.sshd.common.util.Readable;
import org.apache.sshd.common.util.net.SshdSocketAddress;

/** Keeps the tunnel port in forwarded-tcpip messages when the local listener was remapped. */
final class TunnelForwarder extends DefaultForwarder {
  private final ForwardedPortsCollection ports;

  TunnelForwarder(ConnectionService service, ForwardedPortsCollection ports) {
    super(service);
    this.ports = ports;
  }

  @Override
  protected IoAcceptor createIoAcceptor(Factory<? extends IoHandler> handlerFactory) {
    IoHandler delegate = handlerFactory.create();
    return super.createIoAcceptor(() -> new IoHandler() {
      @Override
      public void sessionCreated(IoSession session) throws Exception {
        InetSocketAddress local = (InetSocketAddress) session.getLocalAddress();
        ForwardedPort port = ports.findByLocalPort(local.getPort());
        if (port == null) {
          session.close(true);
          return;
        }
        if (port.getLocalPort() == port.getRemotePort()) {
          delegate.sessionCreated(session);
          return;
        }

        // MINA normally sends the listener port. Override only channel creation;
        // its handler still owns the pending data queue and socket teardown.
        TcpipClientChannel channel = new TcpipClientChannel(
            TcpipClientChannel.Type.Forwarded, session, null);
        SshdSocketAddress destination = new SshdSocketAddress(
            local.getHostString(), port.getRemotePort());
        channel.updateLocalForwardingEntry(new LocalForwardingEntry(destination, destination));
        ConnectionService service = getConnectionService();
        service.registerChannel(channel);
        try {
          session.setAttribute(TcpipClientChannel.class, channel);
          channel.open().addListener(future -> {
            if (!future.isOpened()) {
              service.unregisterChannel(channel);
              channel.close(true);
            }
          });
        } catch (Exception e) {
          session.removeAttribute(TcpipClientChannel.class);
          service.unregisterChannel(channel);
          channel.close(true);
          throw e;
        }
      }

      @Override
      public void sessionClosed(IoSession session) throws Exception {
        delegate.sessionClosed(session);
      }

      @Override
      public void messageReceived(IoSession session, Readable message) throws Exception {
        delegate.messageReceived(session, message);
      }

      @Override
      public void exceptionCaught(IoSession session, Throwable cause) throws Exception {
        delegate.exceptionCaught(session, cause);
      }
    });
  }
}
