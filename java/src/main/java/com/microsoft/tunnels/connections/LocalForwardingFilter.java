// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package com.microsoft.tunnels.connections;

import java.util.Objects;

import org.apache.sshd.common.session.Session;
import org.apache.sshd.common.util.net.SshdSocketAddress;
import org.apache.sshd.server.forward.RejectAllForwardingFilter;

/**
 * Forwarding filter for tunnel clients. Allows local listeners only on the
 * configured local forwarding address, and rejects all other forwarding.
 */
class LocalForwardingFilter extends RejectAllForwardingFilter {
  private final String localForwardingHost;

  LocalForwardingFilter(String localForwardingHost) {
    this.localForwardingHost = Objects.requireNonNull(localForwardingHost, "localForwardingHost");
  }

  @Override
  public boolean canListen(SshdSocketAddress address, Session session) {
    return address != null
        && SshdSocketAddress.isEquivalentHostName(
            localForwardingHost, address.getHostName(), false);
  }
}
