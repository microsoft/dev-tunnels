// <copyright file="FollowRedirectsHttpHandler.cs" company="Microsoft">
// Copyright (c) Microsoft. All rights reserved.
// Licensed under the MIT license.
// </copyright>

using System;
using System.Collections.Generic;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.DevTunnels.Contracts;

namespace Microsoft.DevTunnels.Management;

/// <summary>
/// Follows management API redirects within the configured service trust boundary.
/// </summary>
internal class FollowRedirectsHttpHandler : DelegatingHandler
{
    private const string FollowRedirectsRequestPropertyName = "FollowRedirects";

    private static readonly string[] FirstPartyServiceZones = new[]
    {
        TunnelServiceProperties.Production,
        TunnelServiceProperties.Staging,
        TunnelServiceProperties.Development,
    }.Select(service => new Uri(service.ServiceUri).IdnHost["global.".Length..]).ToArray();

    private readonly string? firstPartyServiceZone;
    private volatile IReadOnlyCollection<Uri> additionalTrustedRedirectOrigins = Array.Empty<Uri>();

    public FollowRedirectsHttpHandler(HttpMessageHandler innerHandler, Uri serviceUri)
        : base(innerHandler)
    {
        if (serviceUri.Scheme == Uri.UriSchemeHttps && serviceUri.IsDefaultPort)
        {
            this.firstPartyServiceZone = Array.Find(
                FirstPartyServiceZones, zone =>
                    string.Equals(serviceUri.IdnHost, zone, StringComparison.OrdinalIgnoreCase) ||
                    IsServiceHost(serviceUri.IdnHost, zone));
        }
    }

    public int MaxRedirects { get; set; } = 3;

    public IReadOnlyCollection<Uri> AdditionalTrustedRedirectOrigins
    {
        get => this.additionalTrustedRedirectOrigins;
        set
        {
            ArgumentNullException.ThrowIfNull(value);
            var origins = value.ToArray();
            if (origins.Any(origin => origin == null || !origin.IsAbsoluteUri ||
                origin.Scheme != Uri.UriSchemeHttps || origin.Host.Length == 0 ||
                origin.UserInfo.Length != 0 || origin.PathAndQuery != "/" ||
                origin.Fragment.Length != 0))
            {
                throw new ArgumentException("Redirect origins must be absolute HTTPS origins.", nameof(value));
            }

            this.additionalTrustedRedirectOrigins = Array.AsReadOnly(origins);
        }
    }

    protected override async Task<HttpResponseMessage> SendAsync(
        HttpRequestMessage request,
        CancellationToken cancellation)
    {
        var originalUri = request.RequestUri!;
        var currentUri = originalUri;
        var trustedOrigins = this.AdditionalTrustedRedirectOrigins;
        var response = await base.SendAsync(request, cancellation);

        for (int redirectCount = 0; redirectCount < MaxRedirects &&
            (response.StatusCode == HttpStatusCode.Redirect ||
            response.StatusCode == HttpStatusCode.TemporaryRedirect ||
            response.StatusCode == HttpStatusCode.PermanentRedirect) &&
            IsFollowRedirectsEnabledForRequest(request) &&
            response.Headers.Location is Uri location; redirectCount++)
        {
            if (!Uri.TryCreate(currentUri, location, out var redirectUri) ||
                !IsTrustedRedirect(originalUri, currentUri, redirectUri, trustedOrigins))
            {
                break;
            }

            var redirectedRequest = new HttpRequestMessage
            {
                Method = request.Method,
                RequestUri = redirectUri,
                Content = request.Content,
            };
            foreach (var header in request.Headers)
            {
                // An explicit Host header applies only to the original origin.
                if (string.Equals(header.Key, "Host", StringComparison.OrdinalIgnoreCase) &&
                    !IsSameOrigin(originalUri, redirectUri))
                {
                    continue;
                }

                redirectedRequest.Headers.Add(header.Key, header.Value);
            }

            foreach (var option in request.Options)
            {
                redirectedRequest.Options.Set(new HttpRequestOptionsKey<object?>(option.Key), option.Value);
            }

            response.Dispose();
            response = await base.SendAsync(redirectedRequest, cancellation);
            currentUri = redirectUri;
        }

        return response;
    }

    private bool IsTrustedRedirect(
        Uri originalUri, Uri currentUri, Uri redirectUri, IReadOnlyCollection<Uri> trustedOrigins)
    {
        if (redirectUri.Host.Length == 0 || redirectUri.UserInfo.Length != 0 ||
            (redirectUri.Scheme != Uri.UriSchemeHttp && redirectUri.Scheme != Uri.UriSchemeHttps) ||
            (currentUri.Scheme == Uri.UriSchemeHttps && redirectUri.Scheme != Uri.UriSchemeHttps))
        {
            return false;
        }

        return IsSameOrigin(originalUri, redirectUri) ||
            IsSameOrigin(currentUri, redirectUri) ||
            (this.firstPartyServiceZone != null && redirectUri.Scheme == Uri.UriSchemeHttps &&
                redirectUri.IsDefaultPort && IsServiceHost(redirectUri.IdnHost, this.firstPartyServiceZone)) ||
            trustedOrigins.Any(origin => IsSameOrigin(origin, redirectUri));
    }

    private static bool IsSameOrigin(Uri left, Uri right) =>
        left.Scheme == right.Scheme && left.Port == right.Port &&
        string.Equals(left.IdnHost, right.IdnHost, StringComparison.OrdinalIgnoreCase);

    private static bool IsServiceHost(string host, string zone)
    {
        var separator = host.IndexOf('.');
        if (separator < 0 || !string.Equals(host[(separator + 1)..], zone, StringComparison.OrdinalIgnoreCase))
        {
            return false;
        }

        // Web forwarding shares the DNS zone. Only accept management hostname labels.
        var label = host[..separator].ToLowerInvariant();
        return label == "global" || TunnelConstraints.IsValidClusterId(label);
    }

    public static bool IsFollowRedirectsEnabledForRequest(HttpRequestMessage request)
    {
        IDictionary<string, object?> requestOptions;
        requestOptions = request.Options;

        if (requestOptions.TryGetValue(FollowRedirectsRequestPropertyName, out var value) &&
            value is bool)
        {
            return (bool)value;
        }

        // Redirects are enabled by default for requests unless specifically set to false.
        return true;
    }

    public static void SetFollowRedirectsEnabledForRequest(HttpRequestMessage request, bool value)
    {
        IDictionary<string, object?> requestOptions;
        requestOptions = request.Options;

        requestOptions[FollowRedirectsRequestPropertyName] = value;
    }
}
