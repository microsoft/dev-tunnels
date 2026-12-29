using System.Net;
using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Text.Json;
using Microsoft.DevTunnels.Contracts;
using Microsoft.DevTunnels.Management;
using Xunit;

namespace Microsoft.DevTunnels.Test;
public class TunnelManagementClientTests
{
    private const string TunnelId = "tnnl0001";
    private const string ClusterId = "usw2";

    private readonly CancellationToken timeout = System.Diagnostics.Debugger.IsAttached ? default : new CancellationTokenSource(TimeSpan.FromSeconds(5)).Token;
    private readonly ProductInfoHeaderValue userAgent = TunnelUserAgent.GetUserAgent(typeof(TunnelManagementClientTests).Assembly);
    private readonly Uri tunnelServiceUri = new Uri("https://localhost:3000/");

    [Fact]
    public async Task HttpRequestOptions()
    {
        var options = new TunnelRequestOptions()
        {
            HttpRequestOptions = new Dictionary<string, object>
            {
                { "foo", "bar" },
                { "bazz", 100 },
            }
        };

        var tunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
        };

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                Assert.True(message.Options.TryGetValue(new HttpRequestOptionsKey<string>("foo"), out string strValue) && strValue == "bar");
                Assert.True(message.Options.TryGetValue(new HttpRequestOptionsKey<int>("bazz"), out int intValue) && intValue == 100);

                var result = new HttpResponseMessage(HttpStatusCode.OK);
                result.Content = JsonContent.Create(tunnel);
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        tunnel = await client.GetTunnelAsync(tunnel, options, this.timeout);
        Assert.NotNull(tunnel);
        Assert.Equal(TunnelId, tunnel.TunnelId);
        Assert.Equal(ClusterId, tunnel.ClusterId);
    }

    [Fact]
    public async Task ReportProgress()
    {
        var options = new TunnelRequestOptions()
        {
            HttpRequestOptions = new Dictionary<string, object>
            {
                { "foo", "bar" },
                { "bazz", 100 },
            }
        };

        var tunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
        };

       var handler = new MockHttpMessageHandler(
          (message, ct) =>
          {
              var result = new HttpResponseMessage(HttpStatusCode.OK);
              result.Content = JsonContent.Create(tunnel);
              return Task.FromResult(result);
          });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        var list = new Queue<TunnelReportProgressEventArgs>();
        client.ReportProgress += (object sender, TunnelReportProgressEventArgs e) => {
            list.Enqueue(e);
        };

        await client.GetTunnelPortAsync(tunnel, 9900, options, this.timeout);

        Assert.Equal(TunnelProgress.StartingGetTunnelPort.ToString(), list.Dequeue().Progress);
        Assert.Equal(TunnelProgress.StartingRequestUri.ToString(), list.Dequeue().Progress);
        Assert.Equal(TunnelProgress.StartingRequestConfig.ToString(), list.Dequeue().Progress);
        Assert.Equal(TunnelProgress.StartingSendTunnelRequest.ToString(), list.Dequeue().Progress);
        Assert.Equal(TunnelProgress.CompletedSendTunnelRequest.ToString(), list.Dequeue().Progress);
        Assert.Equal(TunnelProgress.CompletedGetTunnelPort.ToString(), list.Dequeue().Progress);
    }

    [Fact]
    public async Task PreserveAccessTokens()
    {
        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
            AccessTokens = new Dictionary<string, string>
            {
                [TunnelAccessScopes.Manage] = "manage-token-1",
                [TunnelAccessScopes.Connect] = "connect-token-1",
            },
        };

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                var responseTunnel = new Tunnel
                {
                    TunnelId = TunnelId,
                    ClusterId = ClusterId,
                    AccessTokens = new Dictionary<string, string>
                    {
                        [TunnelAccessScopes.Manage] = "manage-token-2",
                        [TunnelAccessScopes.Host] = "host-token-2",
                    },
                };

                var result = new HttpResponseMessage(HttpStatusCode.OK);
                result.Content = JsonContent.Create(responseTunnel);
                return Task.FromResult(result);
            });
        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        var resultTunnel = await client.GetTunnelAsync(requestTunnel, options: null, this.timeout);
        Assert.NotNull(resultTunnel);
        Assert.NotNull(resultTunnel.AccessTokens);

        // Tokens in the request tunnel should be preserved, unless updated by the response.
        Assert.Collection(
            resultTunnel.AccessTokens.OrderBy((item) => item.Key),
            (item) => Assert.Equal(new KeyValuePair<string, string>(
                TunnelAccessScopes.Connect, "connect-token-1"), item), // preserved
            (item) => Assert.Equal(new KeyValuePair<string, string>(
                TunnelAccessScopes.Host, "host-token-2"), item),       // added
            (item) => Assert.Equal(new KeyValuePair<string, string>(
                TunnelAccessScopes.Manage, "manage-token-2"), item));  // updated
    }

    [Fact]
    public async Task CreateTunnelRetriesOnGeneratedIdConflict()
    {
        var requestTunnel = new Tunnel
        {
            ClusterId = ClusterId,

            // Tunnel ID is not set, so the client will generate one.
        };

        var callCount = 0;
        string firstTunnelId = null;
        string secondTunnelId = null;

        var handler = new MockHttpMessageHandler(
            async (message, ct) =>
            {
                callCount++;
                Assert.NotNull(message.Content);

                var sentTunnel = await message.Content!.ReadFromJsonAsync<Tunnel>(cancellationToken: ct);
                Assert.NotNull(sentTunnel);
                Assert.False(string.IsNullOrEmpty(sentTunnel!.TunnelId));

                if (callCount == 1)
                {
                    firstTunnelId = sentTunnel.TunnelId;
                    var conflictResult = new HttpResponseMessage(HttpStatusCode.Conflict);
                    conflictResult.RequestMessage = message;
                    return conflictResult;
                }

                secondTunnelId = sentTunnel.TunnelId;

                var responseTunnel = new Tunnel
                {
                    TunnelId = sentTunnel.TunnelId,
                    ClusterId = ClusterId,
                };

                var result = new HttpResponseMessage(HttpStatusCode.OK);
                result.Content = JsonContent.Create(responseTunnel);
                return result;
            });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        var resultTunnel = await client.CreateTunnelAsync(requestTunnel, options: null, this.timeout);

        Assert.Equal(2, callCount);
        Assert.NotNull(firstTunnelId);
        Assert.NotNull(secondTunnelId);
        Assert.Equal(secondTunnelId, resultTunnel.TunnelId);
        Assert.Equal(resultTunnel.TunnelId, requestTunnel.TunnelId);
    }

    [Fact]
    public async Task HandleFirewallResponse()
    {
        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                var result = new HttpResponseMessage(HttpStatusCode.Forbidden)
                {
                    RequestMessage = message,
                };
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
        };

        var ex = await Assert.ThrowsAsync<UnauthorizedAccessException>(
            () => client.GetTunnelAsync(requestTunnel, options: null, this.timeout));
        Assert.Contains("firewall", ex.Message);
        Assert.Contains(tunnelServiceUri.Host, ex.Message);
    }

    [Fact]
    public async Task HandlePolicyFailureResponse()
    {
        const string policyRequirement1 = "DisableAnonymousAccessRequirement";
        const string policyRequirement2 = "DisableAnonymousAccessRequirement";

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                var result = new HttpResponseMessage(HttpStatusCode.Unauthorized)
                {
                    RequestMessage = message,
                };
                result.Headers.Add("X-Enterprise-Policy-Failure", policyRequirement1);
                result.Headers.Add("X-Enterprise-Policy-Failure", policyRequirement2);
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
        };

        var ex = await Assert.ThrowsAsync<UnauthorizedAccessException>(
            () => client.GetTunnelAsync(requestTunnel, options: null, this.timeout));
        Assert.Collection(
            ex.GetEnterprisePolicyRequirements(),
            (r) => Assert.Equal(policyRequirement1, r),
            (r) => Assert.Equal(policyRequirement2, r));
    }

    [Fact]
    public async Task CustomDomainDoesNotModifyHostname()
    {
        Uri capturedUri = null;
        var tunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
        };

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                capturedUri = message.RequestUri;
                var result = new HttpResponseMessage(HttpStatusCode.OK);
                result.Content = JsonContent.Create(tunnel);
                return Task.FromResult(result);
            });

        var client = TunnelManagementClient.ForCustomDomain(
            "app.github.dev",
            new[] { this.userAgent },
            httpHandler: handler);

        await client.GetTunnelAsync(tunnel, options: null, this.timeout);

        Assert.NotNull(capturedUri);
        Assert.Equal("cp.app.github.dev", capturedUri.Host);
    }

    [Theory]
    [InlineData("global.rel.tunnels.api.visualstudio.com", "usw2.rel.tunnels.api.visualstudio.com")]
    [InlineData("asse.rel.tunnels.ppe.api.visualstudio.com", "usw2.rel.tunnels.ppe.api.visualstudio.com")]
    [InlineData("global.ci.tunnels.dev.api.visualstudio.com", "usw2.ci.tunnels.dev.api.visualstudio.com")]
    [InlineData("rel.tunnels.api.visualstudio.com", "usw2.rel.tunnels.api.visualstudio.com")]
    public async Task FollowsTrustedRegionalRedirectAndResolvesRelativeHop(string serviceHost, string regionHost)
    {
        var tunnel = new Tunnel { Name = "test-tunnel", Description = "updated" };
        var auth = new AuthenticationHeaderValue("Bearer", "test-token");
        var requests = new List<HttpRequestMessage>();
        var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requests.Add(message);
            return Task.FromResult(requests.Count switch
            {
                1 => RedirectResponse(
                    new Uri($"https://{regionHost}{message.RequestUri.PathAndQuery}")),
                2 => RedirectResponse(new Uri("/tunnels/updated", UriKind.Relative)),
                _ => new HttpResponseMessage(HttpStatusCode.OK) { Content = JsonContent.Create(tunnel) },
            });
        });
        await using var client = new TunnelManagementClient(
            this.userAgent, () => Task.FromResult(auth), new Uri($"https://{serviceHost}/"), handler);
        var options = new TunnelRequestOptions
        {
            AdditionalHeaders = new Dictionary<string, string> { ["Host"] = serviceHost },
            HttpRequestOptions = new Dictionary<string, object> { ["test-option"] = "preserved" },
        };

        var result = await client.UpdateTunnelAsync(tunnel, options, this.timeout);

        Assert.Equal(tunnel.Name, result.Name);
        Assert.Equal(3, requests.Count);
        Assert.Equal(regionHost, requests[1].RequestUri.Host);
        Assert.Equal(new Uri($"https://{regionHost}/tunnels/updated"), requests[2].RequestUri);
        foreach (var request in requests.Skip(1))
        {
            Assert.Equal(HttpMethod.Put, request.Method);
            Assert.Equal(auth, request.Headers.Authorization);
            Assert.Null(request.Headers.Host);
            Assert.True(request.Options.TryGetValue(
                new HttpRequestOptionsKey<string>("test-option"), out var option));
            Assert.Equal("preserved", option);
            using var body = JsonDocument.Parse(await request.Content.ReadAsStringAsync(this.timeout));
            Assert.Equal(tunnel.Description, body.RootElement.GetProperty("description").GetString());
        }
    }

    [Theory]
    [InlineData("https://outside.invalid/tunnels")]
    [InlineData("http://usw2.rel.tunnels.api.visualstudio.com/tunnels")]
    [InlineData("https://usw2.rel.tunnels.api.visualstudio.com:8443/tunnels")]
    [InlineData("https://usw2.rel.tunnels.ppe.api.visualstudio.com/tunnels")]
    [InlineData("https://forwarding-3000.rel.tunnels.api.visualstudio.com/tunnels")]
    [InlineData("https://rel.tunnels.api.visualstudio.com/tunnels")]
    [InlineData("https://user:pass@usw2.rel.tunnels.api.visualstudio.com/tunnels")]
    [InlineData("//outside.invalid/tunnels")]
    public async Task StopsAtUntrustedHopAfterTrustedRedirect(string untrustedLocation)
    {
        var trustedLocation = new Uri("https://usw2.rel.tunnels.api.visualstudio.com/tunnels/test-tunnel");
        var rejectedLocation = new Uri(untrustedLocation, UriKind.RelativeOrAbsolute);
        var requests = new List<Uri>();
        var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requests.Add(message.RequestUri);
            return Task.FromResult(requests.Count == 1
                ? RedirectResponse(trustedLocation)
                : RedirectResponse(rejectedLocation, HttpStatusCode.PermanentRedirect));
        });
        await using var client = new TunnelManagementClient(this.userAgent, httpHandler: handler);

        var error = await Assert.ThrowsAsync<HttpRequestException>(() =>
            client.GetTunnelAsync(new Tunnel { Name = "test-tunnel" }, null, this.timeout));

        Assert.Equal(HttpStatusCode.PermanentRedirect, error.StatusCode);
        Assert.Equal(rejectedLocation, error.Data["Location"]);
        Assert.Equal(2, requests.Count);
        Assert.Equal(trustedLocation, requests[1]);
    }

    [Theory]
    [InlineData("https://cp.example.invalid/", "https://region.example.invalid:8443/", true)]
    [InlineData("https://cp.example.invalid/", "https://cp.example.invalid/", true)]
    [InlineData("http://cp.example.invalid/", "https://region.example.invalid:8443/", false)]
    public async Task RedirectsBackToOriginalOrigin(
        string serviceOrigin, string intermediateOrigin, bool shouldReturn)
    {
        var serviceUri = new Uri(serviceOrigin);
        var tunnel = new Tunnel { Name = "test-tunnel" };
        var auth = new AuthenticationHeaderValue("Bearer", "test-token");
        var requests = new List<HttpRequestMessage>();
        var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requests.Add(message);
            return Task.FromResult(requests.Count switch
            {
                1 => RedirectResponse(new Uri(new Uri(intermediateOrigin), "/tunnels/regional")),
                2 => RedirectResponse(new Uri(serviceUri, "/tunnels/returned")),
                _ => new HttpResponseMessage(HttpStatusCode.OK) { Content = JsonContent.Create(tunnel) },
            });
        });
        await using var client = new TunnelManagementClient(
            this.userAgent, () => Task.FromResult(auth), serviceUri, handler)
        {
            AdditionalTrustedRedirectOrigins = new[] { new Uri("https://region.example.invalid:8443/") },
        };
        var options = new TunnelRequestOptions
        {
            AdditionalHeaders = new Dictionary<string, string> { ["Host"] = serviceUri.Authority },
        };

        if (shouldReturn)
        {
            Assert.Equal(tunnel.Name, (await client.GetTunnelAsync(tunnel, options, this.timeout)).Name);
            Assert.Equal(3, requests.Count);
            Assert.Equal(new Uri(serviceUri, "/tunnels/returned"), requests[2].RequestUri);
            Assert.Equal(serviceUri.Authority, requests[2].Headers.Host);
            Assert.Equal(auth, requests[2].Headers.Authorization);
            Assert.Equal(
                serviceOrigin == intermediateOrigin ? serviceUri.Authority : null,
                requests[1].Headers.Host);
        }
        else
        {
            await Assert.ThrowsAsync<HttpRequestException>(() =>
                client.GetTunnelAsync(tunnel, options, this.timeout));
            Assert.Equal(2, requests.Count);
        }
    }

    [Fact]
    public async Task AdditionalTrustedRedirectOriginsRejectsNullCollection()
    {
        await using var client = new TunnelManagementClient(this.userAgent, tunnelServiceUri: null);
        Assert.Throws<ArgumentNullException>(() => client.AdditionalTrustedRedirectOrigins = null);
    }

    [Theory]
    [InlineData(null)]
    [InlineData("/relative")]
    [InlineData("http://region.example.invalid/")]
    [InlineData("https://region.example.invalid/path")]
    [InlineData("https://region.example.invalid/?query=value")]
    [InlineData("https://region.example.invalid/#fragment")]
    [InlineData("https://user:pass@region.example.invalid/")]
    public async Task AdditionalTrustedRedirectOriginsRejectsInvalidOrigin(string origin)
    {
        await using var client = new TunnelManagementClient(this.userAgent, tunnelServiceUri: null);
        var origins = new[] { origin == null ? null : new Uri(origin, UriKind.RelativeOrAbsolute) };

        Assert.Throws<ArgumentException>(() => client.AdditionalTrustedRedirectOrigins = origins);
        Assert.Empty(client.AdditionalTrustedRedirectOrigins);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task AdditionalTrustedRedirectOriginsCopiesCallerCollection(bool redirectToOriginalEntry)
    {
        var trustedOrigin = new Uri("https://region.example.invalid/");
        var addedOrigin = new Uri("https://added.example.invalid/");
        var callerOrigins = new List<Uri> { trustedOrigin };
        var target = new Uri(
            redirectToOriginalEntry ? trustedOrigin : addedOrigin, "/tunnels/test-tunnel");
        var tunnel = new Tunnel { Name = "test-tunnel" };
        int requests = 0;
        var handler = new MockHttpMessageHandler((message, ct) => Task.FromResult(++requests == 1
            ? RedirectResponse(target)
            : new HttpResponseMessage(HttpStatusCode.OK) { Content = JsonContent.Create(tunnel) }));
        await using var client = TunnelManagementClient.ForCustomDomain(
            "example.invalid", new[] { this.userAgent }, httpHandler: handler);
        client.AdditionalTrustedRedirectOrigins = callerOrigins;
        callerOrigins.Clear();
        callerOrigins.Add(addedOrigin);

        if (redirectToOriginalEntry)
        {
            Assert.Equal(tunnel.Name, (await client.GetTunnelAsync(tunnel, null, this.timeout)).Name);
            Assert.Equal(2, requests);
        }
        else
        {
            await Assert.ThrowsAsync<HttpRequestException>(() =>
                client.GetTunnelAsync(tunnel, null, this.timeout));
            Assert.Equal(1, requests);
        }
    }

    [Theory]
    [InlineData(false, true, 8443, false)]
    [InlineData(true, false, 8443, false)]
    [InlineData(true, true, 443, false)]
    [InlineData(true, true, 8443, true)]
    public async Task CustomDomainRequiresExplicitRedirectOrigin(
        bool trustOrigin, bool followRedirects, int port, bool shouldFollow)
    {
        var target = new Uri($"https://region.example.invalid:{port}/tunnels/test-tunnel");
        var tunnel = new Tunnel { Name = "test-tunnel" };
        int requests = 0;
        var handler = new MockHttpMessageHandler((message, ct) => Task.FromResult(++requests == 1
            ? RedirectResponse(target, HttpStatusCode.Redirect)
            : new HttpResponseMessage(HttpStatusCode.OK) { Content = JsonContent.Create(tunnel) }));
        await using var client = TunnelManagementClient.ForCustomDomain(
            "example.invalid", new[] { this.userAgent }, httpHandler: handler);
        if (trustOrigin)
        {
            client.AdditionalTrustedRedirectOrigins = new[] { new Uri("https://region.example.invalid:8443/") };
        }

        var options = new TunnelRequestOptions { FollowRedirects = followRedirects };
        if (shouldFollow)
        {
            Assert.Equal(tunnel.Name, (await client.GetTunnelAsync(tunnel, options, this.timeout)).Name);
            Assert.Equal(2, requests);
        }
        else
        {
            var error = await Assert.ThrowsAsync<HttpRequestException>(() =>
                client.GetTunnelAsync(tunnel, options, this.timeout));
            Assert.Equal(HttpStatusCode.Redirect, error.StatusCode);
            Assert.Equal(target, error.Data["Location"]);
            Assert.Equal(1, requests);
        }
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task InternalConnectRequiresExplicitTrustForRegionalRedirect(bool trustRegion)
    {
        const string sourceId = "test-relay";
        const string connectPath = $"/tunnels/{TunnelId}/connect?accessScope=connect";
        var serviceOrigin = new Uri("https://tunnels.svc.cluster.local/");
        var regionalOrigin = new Uri("https://usw2.rel.tunnels.api.visualstudio.com/");
        var redirectUri = new Uri(regionalOrigin, connectPath);
        var tunnel = new Tunnel { ClusterId = "eun1", TunnelId = TunnelId };
        var authorization = new AuthenticationHeaderValue("Bearer", "test-token");
        var requests = new List<Uri>();
        using var handler = new MockHttpMessageHandler(async (message, ct) =>
        {
            Assert.Equal(HttpMethod.Post, message.Method);
            Assert.Equal(authorization, message.Headers.Authorization);
            using var body = JsonDocument.Parse(await message.Content.ReadAsStringAsync(ct));
            Assert.Equal(sourceId, body.RootElement.GetProperty("sourceId").GetString());
            requests.Add(message.RequestUri);
            return requests.Count == 1
                ? RedirectResponse(redirectUri)
                : new HttpResponseMessage(HttpStatusCode.OK) { Content = JsonContent.Create(tunnel) };
        });
        await using var client = new ConnectTestClient(
            this.userAgent, authorization, serviceOrigin, handler);

        if (trustRegion)
        {
            client.AdditionalTrustedRedirectOrigins = new[] { regionalOrigin };
            Assert.Equal(TunnelId, (await client.ConnectAsync(tunnel, sourceId, this.timeout)).TunnelId);
            Assert.Equal(2, requests.Count);
            Assert.Equal(redirectUri, requests[1]);
        }
        else
        {
            var error = await Assert.ThrowsAsync<HttpRequestException>(() =>
                client.ConnectAsync(tunnel, sourceId, this.timeout));
            Assert.Equal(HttpStatusCode.TemporaryRedirect, error.StatusCode);
            Assert.Equal(redirectUri, error.Data["Location"]);
            Assert.Single(requests);
        }

        Assert.Equal(new Uri("https://eun1.tunnels.svc.cluster.local" + connectPath), requests[0]);
    }

    private static HttpResponseMessage RedirectResponse(
        Uri location, HttpStatusCode status = HttpStatusCode.TemporaryRedirect) =>
        new HttpResponseMessage(status) { Headers = { Location = location } };

    [Fact]
    public async Task StandardServiceUriReplacesClusterIdInHostname()
    {
        Uri capturedUri = null;
        var tunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = ClusterId,
        };

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                capturedUri = message.RequestUri;
                var result = new HttpResponseMessage(HttpStatusCode.OK);
                result.Content = JsonContent.Create(tunnel);
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            tunnelServiceUri: new Uri("https://global.rel.tunnels.api.visualstudio.com/"),
            httpHandler: handler);

        await client.GetTunnelAsync(tunnel, options: null, this.timeout);

        Assert.NotNull(capturedUri);
        Assert.StartsWith($"{ClusterId}.", capturedUri.Host);
    }


    [Fact]
    public async Task GetClusterRecommendationsAsync_ReturnsDeserializedResponse()
    {
        const string responseJson = @"{
            ""preferredClusterId"": ""usw2"",
            ""recommendedClusterId"": ""usw4"",
            ""isFallback"": true,
            ""recommendations"": [
                {
                    ""clusterId"": ""usw4"",
                    ""azureLocation"": ""WestUs2"",
                    ""azureGeo"": ""United States"",
                    ""clusterUri"": ""https://usw4.ci.tunnels.dev.api.visualstudio.com"",
                    ""availability"": ""Available"",
                    ""utilizationPercent"": 12.5,
                    ""reason"": ""Preferred cluster available""
                },
                {
                    ""clusterId"": ""usw2"",
                    ""azureLocation"": ""WestUs2"",
                    ""azureGeo"": ""United States"",
                    ""clusterUri"": ""https://usw2.ci.tunnels.dev.api.visualstudio.com"",
                    ""availability"": ""Degraded"",
                    ""utilizationPercent"": 87.0,
                    ""reason"": ""Near capacity""
                }
            ]
        }";

        Uri capturedUri = null;
        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                capturedUri = message.RequestUri;
                var result = new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = new StringContent(
                        responseJson, System.Text.Encoding.UTF8, "application/json"),
                };
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        var response = await client.GetClusterRecommendationsAsync(cancellation: this.timeout);

        Assert.NotNull(response);
        Assert.Equal("usw2", response.PreferredClusterId);
        Assert.Equal("usw4", response.RecommendedClusterId);
        Assert.True(response.IsFallback);
        Assert.Equal(2, response.Recommendations.Length);
        Assert.Equal("usw4", response.Recommendations[0].ClusterId);
        Assert.Equal(ClusterAvailability.Available, response.Recommendations[0].Availability);
        Assert.Equal(12.5, response.Recommendations[0].UtilizationPercent);
        Assert.Equal(ClusterAvailability.Degraded, response.Recommendations[1].Availability);
        Assert.NotNull(capturedUri);
        Assert.Contains("/clusters/recommendations", capturedUri.AbsolutePath);
    }

    [Fact]
    public async Task GetClusterRecommendationsAsync_PassesQueryParameters()
    {
        Uri capturedUri = null;
        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                capturedUri = message.RequestUri;
                var result = new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = new StringContent(
                        "{\"recommendations\":[]}",
                        System.Text.Encoding.UTF8,
                        "application/json"),
                };
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(this.userAgent, null, this.tunnelServiceUri, handler);

        await client.GetClusterRecommendationsAsync(
            preferredClusterId: "usw2", requiredGeo: "us", cancellation: this.timeout);

        Assert.NotNull(capturedUri);
        Assert.Contains("preferredClusterId=usw2", capturedUri.Query);
        Assert.Contains("requiredGeo=us", capturedUri.Query);
    }

    [Fact]
    public async Task CreateTunnelAsync_AutoRecommendsWhenClusterIdNotSet()
    {
        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,

            // ClusterId intentionally not set, so the client auto-recommends.
        };

        var recommendationCalls = 0;
        var createCalls = 0;
        Uri createUri = null;

        var handler = new MockHttpMessageHandler(
            async (message, ct) =>
            {
                if (message.RequestUri!.AbsolutePath.EndsWith("/recommendations"))
                {
                    recommendationCalls++;
                    var recResult = new HttpResponseMessage(HttpStatusCode.OK)
                    {
                        RequestMessage = message,
                        Content = new StringContent(
                            "{\"recommendedClusterId\":\"usw4\",\"recommendations\":[]}",
                            System.Text.Encoding.UTF8,
                            "application/json"),
                    };
                    return recResult;
                }

                createCalls++;
                createUri = message.RequestUri;
                var sentTunnel = await message.Content!.ReadFromJsonAsync<Tunnel>(
                    cancellationToken: ct);
                var responseTunnel = new Tunnel
                {
                    TunnelId = sentTunnel!.TunnelId,
                    ClusterId = "usw4",
                };
                var result = new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = JsonContent.Create(responseTunnel),
                };
                return result;
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            tunnelServiceUri: new Uri("https://global.rel.tunnels.api.visualstudio.com/"),
            httpHandler: handler);

        var resultTunnel = await client.CreateTunnelAsync(
            requestTunnel, options: null, this.timeout);

        Assert.Equal(1, recommendationCalls);
        Assert.Equal(1, createCalls);
        Assert.Equal("usw4", requestTunnel.ClusterId);
        Assert.NotNull(createUri);
        Assert.StartsWith("usw4.", createUri.Host);
        Assert.NotNull(resultTunnel);
    }

    [Fact]
    public async Task CreateTunnelAsync_ForwardsRequiredGeoFromOptionsToRecommendation()
    {
        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,

            // ClusterId intentionally not set, so the client auto-recommends.
        };

        Uri recommendationUri = null;
        Uri createUri = null;

        var handler = new MockHttpMessageHandler(
            async (message, ct) =>
            {
                if (message.RequestUri!.AbsolutePath.EndsWith("/recommendations"))
                {
                    recommendationUri = message.RequestUri;
                    return new HttpResponseMessage(HttpStatusCode.OK)
                    {
                        RequestMessage = message,
                        Content = new StringContent(
                            "{\"recommendedClusterId\":\"usw4\",\"recommendations\":[]}",
                            System.Text.Encoding.UTF8,
                            "application/json"),
                    };
                }

                createUri = message.RequestUri;
                var sentTunnel = await message.Content!.ReadFromJsonAsync<Tunnel>(
                    cancellationToken: ct);
                var responseTunnel = new Tunnel
                {
                    TunnelId = sentTunnel!.TunnelId,
                    ClusterId = "usw4",
                };
                return new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = JsonContent.Create(responseTunnel),
                };
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            tunnelServiceUri: new Uri("https://global.rel.tunnels.api.visualstudio.com/"),
            httpHandler: handler);

        var options = new TunnelRequestOptions { RequiredGeo = "us" };
        await client.CreateTunnelAsync(requestTunnel, options, this.timeout);

        // requiredGeo flows to the recommendations request...
        Assert.NotNull(recommendationUri);
        Assert.Contains("requiredGeo=us", recommendationUri.Query);

        // ...but is NOT included on the create-tunnel request itself.
        Assert.NotNull(createUri);
        Assert.DoesNotContain("requiredGeo", createUri.Query);
    }

    [Fact]
    public async Task CreateTunnelAsync_SkipsRecommendWhenClusterIdSet()
    {
        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,
            ClusterId = "usw2",
        };

        var recommendationCalls = 0;
        var createCalls = 0;
        Uri createUri = null;

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                if (message.RequestUri!.AbsolutePath.EndsWith("/recommendations"))
                {
                    recommendationCalls++;
                }
                else
                {
                    createCalls++;
                    createUri = message.RequestUri;
                }

                var result = new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = JsonContent.Create(requestTunnel),
                };
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            tunnelServiceUri: new Uri("https://global.rel.tunnels.api.visualstudio.com/"),
            httpHandler: handler);

        await client.CreateTunnelAsync(requestTunnel, options: null, this.timeout);

        Assert.Equal(0, recommendationCalls);
        Assert.Equal(1, createCalls);
        Assert.NotNull(createUri);
        Assert.StartsWith("usw2.", createUri.Host);
    }

    [Fact]
    public async Task CreateTunnelAsync_FallsBackOnRecommendFailure()
    {
        var requestTunnel = new Tunnel
        {
            TunnelId = TunnelId,

            // ClusterId not set; recommendations call will fail.
        };

        var createCalls = 0;
        Uri createUri = null;

        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                if (message.RequestUri!.AbsolutePath.EndsWith("/recommendations"))
                {
                    var failure = new HttpResponseMessage(HttpStatusCode.InternalServerError)
                    {
                        RequestMessage = message,
                    };
                    return Task.FromResult(failure);
                }

                createCalls++;
                createUri = message.RequestUri;
                var result = new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = JsonContent.Create(requestTunnel),
                };
                return Task.FromResult(result);
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            tunnelServiceUri: new Uri("https://global.rel.tunnels.api.visualstudio.com/"),
            httpHandler: handler);

        var resultTunnel = await client.CreateTunnelAsync(
            requestTunnel, options: null, this.timeout);

        Assert.Equal(1, createCalls);
        Assert.Null(requestTunnel.ClusterId);
        Assert.NotNull(createUri);

        // No cluster prefix was added: routing falls back to the global hostname.
        Assert.Equal("global.rel.tunnels.api.visualstudio.com", createUri.Host);
        Assert.NotNull(resultTunnel);
    }

    [Fact]
    public async Task GetClusterRecommendationsAsync_SendsAuthTokenWhenAvailable()
    {
        AuthenticationHeaderValue capturedAuth = null;
        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                capturedAuth = message.Headers.Authorization;
                return Task.FromResult(RecommendationResponse(message, "usw4"));
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            () => Task.FromResult(new AuthenticationHeaderValue("Bearer", "token1")),
            this.tunnelServiceUri,
            handler);

        await client.GetClusterRecommendationsAsync(cancellation: this.timeout);

        // Without this the service cannot identify the caller, so every caller resolves to
        // the default tier no matter what tiers are configured.
        Assert.NotNull(capturedAuth);
        Assert.Equal("Bearer", capturedAuth.Scheme);
        Assert.Equal("token1", capturedAuth.Parameter);
    }

    [Fact]
    public async Task GetClusterRecommendationsAsync_SendsNoAuthHeaderWhenNoToken()
    {
        var requests = 0;
        var sawAuthHeader = false;
        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                requests++;
                sawAuthHeader |= message.Headers.Authorization != null;
                return Task.FromResult(RecommendationResponse(message, "usw4"));
            });

        // No token callback, which is the default for an unauthenticated client.
        var client = new TunnelManagementClient(
            this.userAgent, null, this.tunnelServiceUri, handler);

        var response = await client.GetClusterRecommendationsAsync(cancellation: this.timeout);

        // The anonymous path must be unchanged: a header-less request still succeeds, and no
        // retry is attempted because nothing was rejected.
        Assert.False(sawAuthHeader);
        Assert.Equal(1, requests);
        Assert.Equal("usw4", response.RecommendedClusterId);
    }

    [Fact]
    public async Task GetClusterRecommendationsAsync_RetriesAnonymouslyWhenTokenRejected()
    {
        var authedAttempts = 0;
        var anonymousAttempts = 0;
        var handler = new MockHttpMessageHandler(
            (message, ct) =>
            {
                if (message.Headers.Authorization != null)
                {
                    authedAttempts++;
                    return Task.FromResult(new HttpResponseMessage(HttpStatusCode.Unauthorized)
                    {
                        RequestMessage = message,
                    });
                }

                anonymousAttempts++;
                return Task.FromResult(RecommendationResponse(message, "usw4"));
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            () => Task.FromResult(new AuthenticationHeaderValue("Bearer", "expired")),
            this.tunnelServiceUri,
            handler);

        var response = await client.GetClusterRecommendationsAsync(cancellation: this.timeout);

        // The service rejects a bad token before the controller runs, so it never degrades to
        // anonymous on its own. Without the retry one expired token silently disables
        // recommendation-based routing and the caller falls back to Traffic Manager.
        Assert.Equal(1, authedAttempts);
        Assert.Equal(1, anonymousAttempts);
        Assert.Equal("usw4", response.RecommendedClusterId);
    }

    [Fact]
    public async Task CreateTunnelAsync_ReportsRecommendedClusterSource()
    {
        var (client, events, headers) = CreateClientCapturingClusterSource(
            (message, ct) => Task.FromResult(RecommendationResponse(message, "usw4")),
            userToken: null);

        await client.CreateTunnelAsync(
            new Tunnel { TunnelId = TunnelId }, options: null, this.timeout);

        var selection = Assert.Single(events);
        Assert.Equal(TunnelClusterSource.Recommended, selection.Source);
        Assert.Equal("usw4", selection.ClusterId);
        Assert.False(selection.IsFallback);
        Assert.Null(selection.Exception);
        Assert.Equal("recommended", Assert.Single(headers));
    }

    [Fact]
    public async Task CreateTunnelAsync_ReportsWhenTokenWasRejectedButRoutingRecovered()
    {
        var (client, events, headers) = CreateClientCapturingClusterSource(
            (message, ct) => Task.FromResult(
                message.Headers.Authorization != null
                    ? new HttpResponseMessage(HttpStatusCode.Unauthorized) { RequestMessage = message }
                    : RecommendationResponse(message, "usw4")),
            userToken: "expired");

        await client.CreateTunnelAsync(
            new Tunnel { TunnelId = TunnelId }, options: null, this.timeout);

        // This is the case that is otherwise completely invisible: the tunnel lands on the
        // right cluster, so nothing looks wrong, but the caller was not identified and cannot
        // be assigned a tier.
        var selection = Assert.Single(events);
        Assert.Equal(TunnelClusterSource.RecommendedAfterAuthRejected, selection.Source);
        Assert.Equal("usw4", selection.ClusterId);
        Assert.False(selection.IsFallback);
        Assert.Equal("recommended-after-auth-rejected", Assert.Single(headers));
    }

    [Fact]
    public async Task CreateTunnelAsync_ReportsFallbackWhenRecommendationFails()
    {
        var (client, events, headers) = CreateClientCapturingClusterSource(
            (message, ct) => Task.FromResult(
                new HttpResponseMessage(HttpStatusCode.InternalServerError)
                {
                    RequestMessage = message,
                }),
            userToken: null);

        await client.CreateTunnelAsync(
            new Tunnel { TunnelId = TunnelId }, options: null, this.timeout);

        var selection = Assert.Single(events);
        Assert.Equal(TunnelClusterSource.FallbackError, selection.Source);
        Assert.True(selection.IsFallback);
        Assert.NotNull(selection.Exception);
        Assert.Equal("fallback-error", Assert.Single(headers));
    }

    [Fact]
    public async Task CreateTunnelAsync_ReportsFallbackWhenRecommendedClusterIsInvalid()
    {
        var (client, events, headers) = CreateClientCapturingClusterSource(
            (message, ct) => Task.FromResult(RecommendationResponse(message, "not-a-cluster")),
            userToken: null);
        var tunnel = new Tunnel { TunnelId = TunnelId };

        await client.CreateTunnelAsync(tunnel, options: null, this.timeout);

        var selection = Assert.Single(events);
        Assert.Equal(TunnelClusterSource.FallbackError, selection.Source);
        Assert.IsType<ArgumentException>(selection.Exception);
        Assert.Null(tunnel.ClusterId);
        Assert.Equal("fallback-error", Assert.Single(headers));
    }

    [Fact]
    public async Task CreateTunnelAsync_ReportsFallbackWhenRecommendationReturnsNoCluster()
    {
        var (client, events, headers) = CreateClientCapturingClusterSource(
            (message, ct) => Task.FromResult(RecommendationResponse(message, clusterId: null)),
            userToken: null);

        await client.CreateTunnelAsync(
            new Tunnel { TunnelId = TunnelId }, options: null, this.timeout);

        var selection = Assert.Single(events);
        Assert.Equal(TunnelClusterSource.FallbackEmpty, selection.Source);
        Assert.True(selection.IsFallback);
        Assert.Null(selection.Exception);
        Assert.Equal("fallback-empty", Assert.Single(headers));
    }

    [Fact]
    public async Task CreateTunnelAsync_ReportsExplicitSourceWithoutCallingRecommendations()
    {
        var recommendationCalls = 0;
        var (client, events, headers) = CreateClientCapturingClusterSource(
            (message, ct) =>
            {
                recommendationCalls++;
                return Task.FromResult(RecommendationResponse(message, "usw4"));
            },
            userToken: null);

        await client.CreateTunnelAsync(
            new Tunnel { TunnelId = TunnelId, ClusterId = ClusterId },
            options: null,
            this.timeout);

        Assert.Equal(0, recommendationCalls);
        Assert.Empty(events);
        Assert.Equal("explicit", Assert.Single(headers));
    }

    private static HttpResponseMessage RecommendationResponse(
        HttpRequestMessage message, string clusterId)
    {
        var json = clusterId == null
            ? "{\"recommendations\":[]}"
            : $"{{\"recommendedClusterId\":\"{clusterId}\",\"recommendations\":[]}}";
        return new HttpResponseMessage(HttpStatusCode.OK)
        {
            RequestMessage = message,
            Content = new StringContent(json, System.Text.Encoding.UTF8, "application/json"),
        };
    }

    /// <summary>
    /// Builds a client whose recommendation responses are supplied by the caller, capturing
    /// both the raised selection events and the cluster-source header sent on create.
    /// </summary>
    private (TunnelManagementClient Client,
        List<TunnelClusterSelectionEventArgs> Events,
        List<string> Headers) CreateClientCapturingClusterSource(
        Func<HttpRequestMessage, CancellationToken, Task<HttpResponseMessage>> onRecommendation,
        string userToken)
    {
        var headers = new List<string>();
        var handler = new MockHttpMessageHandler(
            async (message, ct) =>
            {
                if (message.RequestUri!.AbsolutePath.EndsWith("/recommendations"))
                {
                    return await onRecommendation(message, ct);
                }

                if (message.Headers.TryGetValues("X-Tunnel-Cluster-Source", out var values))
                {
                    headers.AddRange(values);
                }

                var sentTunnel = await message.Content!.ReadFromJsonAsync<Tunnel>(
                    cancellationToken: ct);
                return new HttpResponseMessage(HttpStatusCode.OK)
                {
                    RequestMessage = message,
                    Content = JsonContent.Create(
                        new Tunnel { TunnelId = sentTunnel!.TunnelId }),
                };
            });

        var client = new TunnelManagementClient(
            this.userAgent,
            userToken == null
                ? null
                : () => Task.FromResult(new AuthenticationHeaderValue("Bearer", userToken)),
            new Uri("https://global.rel.tunnels.api.visualstudio.com/"),
            handler);

        var events = new List<TunnelClusterSelectionEventArgs>();
        client.ClusterSelected += (_, e) => events.Add(e);
        return (client, events, headers);
    }

    [Theory]
    [InlineData("usw2", "usw2.rel.tunnels.api.visualstudio.com")]
    [InlineData("euw", "euw.rel.tunnels.api.visualstudio.com")]
    [InlineData("USW2", "usw2.rel.tunnels.api.visualstudio.com")]
    [InlineData(null, "global.rel.tunnels.api.visualstudio.com")]
    [InlineData("", "global.rel.tunnels.api.visualstudio.com")]
    public async Task ValidClusterIdRoutesToRegionalHost(string clusterId, string expectedHost)
    {
        var serviceUri = new Uri("https://global.rel.tunnels.api.visualstudio.com/");
        var requests = new List<Uri>();
        using var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requests.Add(message.RequestUri);
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK)
            {
                Content = JsonContent.Create(new TunnelListByRegionResponse()),
            });
        });
        var client = new TunnelManagementClient(this.userAgent, null, serviceUri, handler);

        await client.ListTunnelsAsync(clusterId, null, null, null, this.timeout);

        var requestUri = Assert.Single(requests);
        Assert.Equal(Uri.UriSchemeHttps, requestUri.Scheme);
        Assert.Equal(expectedHost, requestUri.Host);
        Assert.Equal(443, requestUri.Port);
    }

    [Fact]
    public async Task ValidClusterIdPreservesCustomServiceOrigin()
    {
        var serviceUri = new Uri("https://tunnels.contoso.test:8443/");
        var requests = new List<Uri>();
        using var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requests.Add(message.RequestUri);
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK)
            {
                Content = JsonContent.Create(new TunnelListByRegionResponse()),
            });
        });
        var client = new TunnelManagementClient(this.userAgent, null, serviceUri, handler);

        await client.ListTunnelsAsync(ClusterId, null, null, null, this.timeout);

        var requestUri = Assert.Single(requests);
        Assert.Equal(Uri.UriSchemeHttps, requestUri.Scheme);
        Assert.Equal($"{ClusterId}.tunnels.contoso.test", requestUri.Host);
        Assert.Equal(8443, requestUri.Port);
    }

    [Theory]
    [InlineData("localhost")]
    [InlineData("us")]
    [InlineData("usw2 ")]
    [InlineData("usw2\n")]
    [InlineData("usw2.eun1")]
    [InlineData("not-a-cluster")]
    public async Task InvalidClusterIdRejectedBeforeCredentialsOrDispatch(string clusterId)
    {
        var serviceUri = new Uri("https://global.rel.tunnels.api.visualstudio.com/");
        var callbackCount = 0;
        var requestCount = 0;
        using var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requestCount++;
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK));
        });
        var client = new TunnelManagementClient(
            this.userAgent,
            () =>
            {
                callbackCount++;
                return Task.FromResult<AuthenticationHeaderValue>(new("Bearer", "test-token"));
            },
            serviceUri,
            handler);

        await Assert.ThrowsAsync<ArgumentException>(() =>
            client.ListTunnelsAsync(clusterId, null, null, null, this.timeout));
        await Assert.ThrowsAsync<ArgumentException>(() =>
            client.GetTunnelAsync(
                new Tunnel { TunnelId = TunnelId, ClusterId = clusterId }, null, this.timeout));

        Assert.Equal(0, callbackCount);
        Assert.Equal(0, requestCount);
    }

    [Theory]
    [InlineData(null, "usw2", "usw2")]
    [InlineData(null, "USW2", "usw2")]
    [InlineData("euw", "usw2", "euw")] // An explicit cluster takes precedence over the token.
    [InlineData(null, "usw2.eun1", null)]
    public async Task TunnelPlanTokenClusterIdValidatedBeforeCredentialAttachedOrDispatch(
        string requestClusterId, string tokenClusterId, string expectedCluster)
    {
        var serviceUri = new Uri("https://global.rel.tunnels.api.visualstudio.com/");
        var tokenBody = Convert.ToBase64String(
            JsonSerializer.SerializeToUtf8Bytes(new { clusterId = tokenClusterId }))
            .TrimEnd('=').Replace('+', '-').Replace('/', '_');
        var authorization = new AuthenticationHeaderValue(
            TunnelAuthenticationSchemes.TunnelPlan, $"e30.{tokenBody}.sig");
        var callbackCount = 0;
        var requests = new List<HttpRequestMessage>();
        using var handler = new MockHttpMessageHandler((message, ct) =>
        {
            requests.Add(message);
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK)
            {
                Content = JsonContent.Create(new TunnelListByRegionResponse()),
            });
        });
        var client = new TunnelManagementClient(
            this.userAgent,
            () =>
            {
                callbackCount++;
                return Task.FromResult(authorization);
            },
            serviceUri,
            handler);

        if (expectedCluster != null)
        {
            await client.ListTunnelsAsync(requestClusterId, null, null, null, this.timeout);
            var request = Assert.Single(requests);
            var requestUri = request.RequestUri;
            Assert.Equal(Uri.UriSchemeHttps, requestUri.Scheme);
            Assert.Equal($"{expectedCluster}.rel.tunnels.api.visualstudio.com", requestUri.Host);
            Assert.Equal(443, requestUri.Port);
            Assert.Equal(requestClusterId == null, requestUri.Query.Contains("global=true"));
            Assert.Same(authorization, request.Headers.Authorization);
        }
        else
        {
            await Assert.ThrowsAsync<ArgumentException>(() =>
                client.ListTunnelsAsync(requestClusterId, null, null, null, this.timeout));

            // The cluster ID is carried inside the credential, so the callback must run once to
            // obtain it; the credential is then rejected before being attached or sent.
            Assert.Empty(requests);
        }

        Assert.Equal(1, callbackCount);
    }

    private sealed class ConnectTestClient(
        ProductInfoHeaderValue userAgent,
        AuthenticationHeaderValue authorization,
        Uri serviceUri,
        HttpMessageHandler handler)
        : TunnelManagementClient(userAgent, () => Task.FromResult(authorization), serviceUri, handler)
    {
        public Task<Tunnel> ConnectAsync(Tunnel tunnel, string sourceId, CancellationToken cancellation) =>
            this.SendTunnelRequestAsync<object, Tunnel>(
                HttpMethod.Post,
                tunnel,
                new[] { TunnelAccessScopes.Connect },
                path: "/connect",
                query: "accessScope=connect",
                options: new TunnelRequestOptions { FollowRedirects = true },
                body: new { sourceId },
                cancellation);
    }

    private sealed class MockHttpMessageHandler : DelegatingHandler
    {
        private readonly Func<HttpRequestMessage, CancellationToken, Task<HttpResponseMessage>> handler;

        public MockHttpMessageHandler(Func<HttpRequestMessage, CancellationToken, Task<HttpResponseMessage>> handler)
            : base(new HttpClientHandler
            {
                AllowAutoRedirect = false,
                UseDefaultCredentials = false,
            })
        {
            this.handler = Requires.NotNull(handler, nameof(handler));
        }

        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken) =>
            this.handler(request, cancellationToken);
    }
}

