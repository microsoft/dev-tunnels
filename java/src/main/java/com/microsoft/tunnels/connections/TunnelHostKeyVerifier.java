// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package com.microsoft.tunnels.connections;

import java.net.SocketAddress;
import java.security.PublicKey;
import java.util.Arrays;
import java.util.Base64;
import java.util.Collections;
import java.util.List;

import org.apache.sshd.client.keyverifier.ServerKeyVerifier;
import org.apache.sshd.client.session.ClientSession;
import org.apache.sshd.common.util.buffer.ByteArrayBuffer;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;

/**
 * Verifies the tunnel host's SSH public key against the host public keys
 * published in the tunnel endpoint.
 */
class TunnelHostKeyVerifier implements ServerKeyVerifier {
  private static final Logger logger = LoggerFactory.getLogger(TunnelHostKeyVerifier.class);

  private final List<String> hostPublicKeys;

  TunnelHostKeyVerifier(String[] hostPublicKeys) {
    this.hostPublicKeys = hostPublicKeys == null
        ? null
        : Collections.unmodifiableList(Arrays.asList(hostPublicKeys.clone()));
  }

  @Override
  public boolean verifyServerKey(
      ClientSession clientSession, SocketAddress remoteAddress, PublicKey serverKey) {
    String hostKey = encodePublicKey(serverKey);

    // Same as the C# and TypeScript clients: skip verification only when the
    // endpoint has no host keys. An empty array matches no key.
    if (hostPublicKeys == null) {
      logger.warn("Host identity could not be verified because no public keys were provided.");
      logger.debug("Host key: {}", hostKey);
      return true;
    }

    if (hostPublicKeys.contains(hostKey)) {
      logger.debug("Verified host identity with public key {}", hostKey);
      return true;
    }

    logger.error("Host public key verification failed.");
    logger.debug("Host key: {}", hostKey);
    logger.debug("Expected key(s): {}", String.join(", ", hostPublicKeys));
    return false;
  }

  /**
   * Encodes a public key in the format that tunnel hosts publish: standard
   * base64 of the SSH public key blob.
   */
  static String encodePublicKey(PublicKey key) {
    ByteArrayBuffer buffer = new ByteArrayBuffer();
    buffer.putRawPublicKey(key);
    return Base64.getEncoder().encodeToString(buffer.getCompactData());
  }
}
