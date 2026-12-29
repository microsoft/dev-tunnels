// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

package tunnels

import (
	"bytes"
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"reflect"
	"sort"
	"strings"
)

var ServiceProperties = TunnelServiceProperties{
	ServiceURI:           fmt.Sprintf("https://%s/", prodDnsName),
	ServiceAppID:         prodFirstPartyAppID,
	ServiceInternalAppID: prodThirdPartyAppID,
	GitHubAppClientID:    prodGitHubAppClientID,
}

var PpeServiceProperties = TunnelServiceProperties{
	ServiceURI:           fmt.Sprintf("https://%s/", ppeDnsName),
	ServiceAppID:         ppeFirstPartyAppID,
	ServiceInternalAppID: ppeThirdPartyAppID,
	GitHubAppClientID:    ppeGitHubAppClientID,
}

var DevServiceProperties = TunnelServiceProperties{
	ServiceURI:           fmt.Sprintf("https://%s/", devDnsName),
	ServiceAppID:         devServiceAppID,
	ServiceInternalAppID: devThirdPartyAppID,
	GitHubAppClientID:    devGitHubAppClientID,
}

// LocalServiceProperties uses the same service app IDs as the development environment,
// but a different GitHub app with localhost callback URLs.
var LocalServiceProperties = TunnelServiceProperties{
	ServiceURI:           fmt.Sprintf("https://%s/", localDnsName),
	ServiceAppID:         devServiceAppID,
	ServiceInternalAppID: devThirdPartyAppID,
	GitHubAppClientID:    localGitHubAppClientID,
}

type tokenProviderfn func() string

const (
	tunnelsApiPath             = "/tunnels"
	userLimitsApiPath          = "/userlimits"
	subjectsApiPath            = "/subjects"
	clustersApiPath            = "/clusters"
	recommendationsApiSubPath  = "/recommendations"
	checkNameAvailabilityPath  = ":checkNameAvailability"
	endpointsApiSubPath        = "/endpoints"
	portsApiSubPath            = "/ports"
	tunnelAuthenticationScheme = "Tunnel"
	clusterSourceHeaderName    = "X-Tunnel-Cluster-Source"
	goUserAgent                = "Dev-Tunnels-Service-Go-SDK/" + PackageVersion
	createNameRetries          = 3
)

var (
	defaultServiceUrl = ServiceProperties.ServiceURI
)

var (
	manageAccessTokenScope       = []TunnelAccessScope{TunnelAccessScopeManage}
	hostAccessTokenScope         = []TunnelAccessScope{TunnelAccessScopeHost}
	managePortsAccessTokenScopes = []TunnelAccessScope{TunnelAccessScopeManage, TunnelAccessScopeManagePorts, TunnelAccessScopeHost}
	readAccessTokenScopes        = []TunnelAccessScope{TunnelAccessScopeManage, TunnelAccessScopeManagePorts, TunnelAccessScopeHost, TunnelAccessScopeConnect}
)

var apiVersions = []string{"2023-09-27-preview"}

// UserAgent contains the name and version of the client.
type UserAgent struct {
	Name    string
	Version string
}

type requestError struct {
	statusCode int
	message    string
}

func (e *requestError) Error() string {
	return e.message
}

// Manager is used to interact with the Visual Studio Tunnel Service APIs.
type Manager struct {
	tokenProvider     tokenProviderfn
	httpClient        *http.Client
	uri               *url.URL
	additionalHeaders map[string]string
	userAgents        []UserAgent
	apiVersion        string
	isCustomDomain    bool

	// OnClusterSelected is an optional callback invoked when a create request selected a
	// cluster via the recommendations API, reporting which path was taken.
	//
	// Set it to surface recommendation failures. When the recommendations call fails the
	// create still succeeds via global routing, so without this a caller has no way to tell
	// that recommendation-based placement stopped working. Invoked only when the caller did
	// not specify a cluster.
	OnClusterSelected func(ClusterSelection)
}

func withPreconditionHeader(
	options *TunnelRequestOptions,
	name string,
	value string,
	preserveExisting bool,
) *TunnelRequestOptions {
	if options == nil {
		options = &TunnelRequestOptions{}
	}

	result := *options
	result.AdditionalHeaders = make(map[string]string, len(options.AdditionalHeaders)+1)
	headers := sortedHeaderNames(options.AdditionalHeaders)
	existingValue := ""
	existingValueFound := false
	for _, header := range headers {
		headerValue := options.AdditionalHeaders[header]
		if strings.EqualFold(header, name) && preserveExisting {
			existingValue = headerValue
			existingValueFound = true
		} else if !strings.EqualFold(header, "If-Match") &&
			!strings.EqualFold(header, "If-None-Match") &&
			!strings.EqualFold(header, "If-Not-Match") {
			result.AdditionalHeaders[header] = headerValue
		}
	}
	if existingValueFound {
		result.AdditionalHeaders[name] = existingValue
	} else {
		result.AdditionalHeaders[name] = value
	}
	return &result
}

func sortedHeaderNames(headers map[string]string) []string {
	names := make([]string, 0, len(headers))
	for name := range headers {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}

func setHeaders(destination http.Header, headers map[string]string) {
	for _, name := range sortedHeaderNames(headers) {
		destination.Set(name, headers[name])
	}
}

// Creates a new Manager used for interacting with the Tunnels APIs.
// tokenProvider is an optional paramater containing a function that returns the access token to use for the request.
// If no tunnelServiceUrl or httpClient is provided, the default values will be used.
// Can return error if userAgent is empty or url is invalid.
func NewManager(userAgents []UserAgent, tp tokenProviderfn, tunnelServiceUrl *url.URL, httpHandler *http.Client, apiVersion string) (*Manager, error) {
	if !contains(apiVersions, apiVersion) {
		return nil, fmt.Errorf("api version must be in %v", apiVersions)
	}
	if len(userAgents) == 0 {
		return nil, fmt.Errorf("user agents cannot be empty")
	}
	if tp == nil {
		tp = func() string {
			return ""
		}
	}

	if tunnelServiceUrl == nil {
		url, err := url.Parse(defaultServiceUrl)
		if err != nil {
			return nil, fmt.Errorf("error parsing default url %w", err)
		}
		tunnelServiceUrl = url
	}

	var client *http.Client
	if httpHandler == nil {
		// tunnels.local.api.visualstudio.com resolves to localhost (for local development).
		if tunnelServiceUrl.Host == "localhost" || tunnelServiceUrl.Host == "tunnels.local.api.visualstudio.com" {
			client = &http.Client{Transport: &http.Transport{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}}}
		} else {
			client = &http.Client{}
		}
	} else {
		client = httpHandler
	}

	return &Manager{tokenProvider: tp, httpClient: client, uri: tunnelServiceUrl, userAgents: userAgents, apiVersion: apiVersion, isCustomDomain: strings.HasPrefix(tunnelServiceUrl.Hostname(), "cp.")}, nil
}

// NewManagerForCustomDomain creates a Manager configured for a custom domain.
// When a custom domain is configured (e.g., "app.github.dev"), control plane calls
// are routed to "cp.{domain}" and cluster ID hostname manipulation is skipped.
func NewManagerForCustomDomain(customDomain string, userAgents []UserAgent, tp tokenProviderfn, httpHandler *http.Client, apiVersion string) (*Manager, error) {
	if customDomain == "" {
		return nil, fmt.Errorf("custom domain cannot be empty")
	}
	serviceUrl, err := url.Parse(fmt.Sprintf("https://cp.%s/", customDomain))
	if err != nil {
		return nil, fmt.Errorf("error parsing custom domain URL: %w", err)
	}
	return NewManager(userAgents, tp, serviceUrl, httpHandler, apiVersion)
}

// Lists tunnels owned by the authenticated user.
// Returns a list of tunnels or an error if the search fails.
func (m *Manager) ListTunnels(
	ctx context.Context, clusterID string, domain string, options *TunnelRequestOptions,
) (ts []*Tunnel, err error) {
	queryParams := url.Values{}
	if clusterID == "" {
		queryParams.Add("global", "true")
	}
	if domain != "" {
		queryParams.Add("domain", domain)
	}
	url, err := m.buildUri(clusterID, tunnelsApiPath, options, queryParams.Encode())
	if err != nil {
		return nil, fmt.Errorf("error creating list tunnel url: %w", err)
	}
	response, err := m.sendTunnelRequest(ctx, nil, options, http.MethodGet, url, nil, nil, readAccessTokenScopes, false)
	if err != nil {
		return nil, fmt.Errorf("error sending list tunnel request: %w", err)
	}
	var tunnelResponse *TunnelListByRegionResponse
	err = json.Unmarshal(response, &tunnelResponse)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel: %w", err)
	}
	for _, region := range tunnelResponse.Value {
		for _, tunnel := range region.Value {
			ts = append(ts, &tunnel)
		}
	}

	return ts, nil
}

// Gets a tunnel by id or name.
// If getting a tunnel by name the domain must be provided if the tunnel is not in the default domain.
// Returns the requested tunnel or an error if the tunnel is not found.
func (m *Manager) GetTunnel(ctx context.Context, tunnel *Tunnel, options *TunnelRequestOptions) (t *Tunnel, err error) {
	url, err := m.buildTunnelSpecificUri(tunnel, "", options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodGet, url, nil, nil, readAccessTokenScopes, true)
	if err != nil {
		return nil, fmt.Errorf("error sending get tunnel request: %w", err)
	}

	// Read response into a tunnel
	err = json.Unmarshal(response, &t)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel: %w", err)
	}

	return t, err
}

// Creates a new tunnel with the properties specified in tunnel.
// Tunnel fields may be nil but the tunnel struct must not be nil.
// Returns the created tunnel or an error if the create fails.
func (m *Manager) CreateTunnel(ctx context.Context, tunnel *Tunnel, options *TunnelRequestOptions) (t *Tunnel, err error) {
	if tunnel == nil {
		return nil, fmt.Errorf("tunnel must be provided")
	}
	idGenerated := false
	if tunnel.TunnelID == "" {
		tunnel.TunnelID = generateTunnelId()
		idGenerated = true
	}

	options = withPreconditionHeader(options, "If-None-Match", "*", false)

	// If the caller didn't specify a cluster, auto-select one via the
	// recommendations API. Failures fall back to global routing.
	clusterSource := ClusterSourceExplicit
	if tunnel.ClusterID == "" {
		recommendations, authRejected, recErr := m.getClusterRecommendations(ctx, "", options.RequiredGeo)
		switch {
		case recErr != nil:
			// Global routing still succeeds, so without reporting this the caller has no
			// indication that recommendation-based placement stopped working.
			if isUnauthorized(recErr) {
				clusterSource = ClusterSourceFallbackAuthFailed
			} else {
				clusterSource = ClusterSourceFallbackError
			}
		case recommendations != nil && recommendations.RecommendedClusterID != "":
			if err := validateClusterIdForHost(recommendations.RecommendedClusterID, m.uri.Hostname()); err != nil {
				recErr = err
				clusterSource = ClusterSourceFallbackError
				break
			}
			tunnel.ClusterID = recommendations.RecommendedClusterID
			if authRejected {
				clusterSource = ClusterSourceRecommendedAfterAuthRejected
			} else {
				clusterSource = ClusterSourceRecommended
			}
		default:
			clusterSource = ClusterSourceFallbackEmpty
		}

		if m.OnClusterSelected != nil {
			m.OnClusterSelected(ClusterSelection{
				Source:    clusterSource,
				ClusterID: tunnel.ClusterID,
				Err:       recErr,
			})
		}
	}

	// Report the client-side selection path to the service. Recommendation fallbacks are
	// otherwise invisible in service telemetry: a create that fell back looks identical to
	// one that was never recommended at all.
	//
	// This is passed explicitly so SDK-generated telemetry takes precedence over a
	// caller-provided header with the same name.
	clusterSourceHeader := map[string]string{clusterSourceHeaderName: string(clusterSource)}

	convertedTunnel, err := tunnel.requestObject()
	convertedTunnel.TunnelID = tunnel.TunnelID
	if err != nil {
		return nil, fmt.Errorf("error converting tunnel for request: %w", err)
	}
	var response []byte

	for i := 0; i < createNameRetries; i++ {
		url, err := m.buildTunnelSpecificUri(tunnel, "", options, "", true)
		if err != nil {
			return nil, fmt.Errorf("error creating request url: %w", err)
		}
		response, err = m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, convertedTunnel, nil, manageAccessTokenScope, false, clusterSourceHeader)
		if err == nil {
			break
		}
		if !idGenerated {
			break
		}
		var requestErr *requestError
		if !errors.As(err, &requestErr) || requestErr.statusCode != http.StatusConflict {
			break
		}
		convertedTunnel.TunnelID = generateTunnelId()
		tunnel.TunnelID = convertedTunnel.TunnelID
	}
	if err != nil {
		return nil, fmt.Errorf("error sending create tunnel request: %w", err)
	}

	// Read response into a tunnel
	err = json.Unmarshal(response, &t)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel: %w", err)
	}

	return t, err
}

// Updates a tunnel's properties, to update a field the field name must be included in updateFields.
// Returns the updated tunnel or an error if the update fails.
func (m *Manager) UpdateTunnel(ctx context.Context, tunnel *Tunnel, updateFields []string, options *TunnelRequestOptions) (t *Tunnel, err error) {
	if tunnel == nil {
		return nil, fmt.Errorf("tunnel must be provided")
	}

	if len(updateFields) > 0 {
		// TunnelID and ClusterID are not updatable but must be supplied in the update body.
		needTunnelID := true
		needClusterID := true
		for _, field := range updateFields {
			if field == "TunnelID" {
				needTunnelID = false
			}
			if field == "ClusterID" {
				needClusterID = false
			}
		}
		if needTunnelID {
			updateFields = append(updateFields, "TunnelID")
		}
		if needClusterID {
			updateFields = append(updateFields, "ClusterID")
		}
	}

	options = withPreconditionHeader(options, "If-Match", "*", true)

	url, err := m.buildTunnelSpecificUri(tunnel, "", options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating request url: %w", err)
	}

	convertedTunnel, err := tunnel.requestObject()
	if err != nil {
		return nil, fmt.Errorf("error converting tunnel for request: %w", err)
	}
	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, convertedTunnel, updateFields, manageAccessTokenScope, false)
	if err != nil {
		return nil, fmt.Errorf("error sending update tunnel request: %w", err)
	}

	// Read response into a tunnel
	err = json.Unmarshal(response, &t)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel: %w", err)
	}

	return t, err
}

// Updates a tunnel's properties or creates a tunnel if it does not exist.
// To update a field the field name must be included in updateFields.
// Returns the updated tunnel or an error if the update fails.
func (m *Manager) CreateOrUpdateTunnel(ctx context.Context, tunnel *Tunnel, options *TunnelRequestOptions) (t *Tunnel, err error) {
	if tunnel == nil {
		return nil, fmt.Errorf("tunnel must be provided")
	}
	if tunnel.TunnelID == "" {
		tunnel.TunnelID = generateTunnelId()
	}
	url, err := m.buildTunnelSpecificUri(tunnel, "", options, "", true)
	if err != nil {
		return nil, fmt.Errorf("error creating request url: %w", err)
	}
	convertedTunnel, err := tunnel.requestObject()
	convertedTunnel.TunnelID = tunnel.TunnelID
	if err != nil {
		return nil, fmt.Errorf("error converting tunnel for request: %w", err)
	}
	var response []byte

	for i := 0; i < createNameRetries; i++ {
		response, err = m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, convertedTunnel, nil, manageAccessTokenScope, false)
		if err != nil {
			convertedTunnel.TunnelID = generateTunnelId()
			tunnel.TunnelID = convertedTunnel.TunnelID
		}
	}
	if err != nil {
		return nil, fmt.Errorf("error sending create tunnel request: %w", err)
	}

	// Read response into a tunnel
	err = json.Unmarshal(response, &t)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel: %w", err)
	}

	return t, err
}

// Deletes a tunnel.
// Returns error if delete fails.
func (m *Manager) DeleteTunnel(ctx context.Context, tunnel *Tunnel, options *TunnelRequestOptions) error {
	url, err := m.buildTunnelSpecificUri(tunnel, "", options, "", false)
	if err != nil {
		return fmt.Errorf("error creating tunnel url: %w", err)
	}
	_, err = m.sendTunnelRequest(ctx, tunnel, options, http.MethodDelete, url, nil, nil, manageAccessTokenScope, true)
	if err != nil {
		return fmt.Errorf("error sending delete tunnel request: %w", err)
	}

	return nil
}

// Updates an endpoint on a tunnel.
// Returns the updated endpoint or an error if the update fails.
func (m *Manager) UpdateTunnelEndpoint(
	ctx context.Context, tunnel *Tunnel, endpoint *TunnelEndpoint, updateFields []string, options *TunnelRequestOptions,
) (te *TunnelEndpoint, err error) {
	if endpoint == nil {
		return nil, fmt.Errorf("endpoint must be provided and must not be nil")
	}
	if endpoint.HostID == "" {
		return nil, fmt.Errorf("endpoint hostId must be provided and must not be nil")
	}
	url, err := m.buildTunnelSpecificUri(tunnel, fmt.Sprintf("%s/%s", endpointsApiSubPath, endpoint.ID), options, fmt.Sprintf("connectionMode=%s", endpoint.ConnectionMode), false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, endpoint, updateFields, hostAccessTokenScope, false)
	if err != nil {
		return nil, fmt.Errorf("error sending update tunnel endpoint request: %w", err)
	}

	// Read response into a tunnel endpoint
	err = json.Unmarshal(response, &te)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel: %w", err)
	}

	var newEndpoints []TunnelEndpoint
	for _, ep := range tunnel.Endpoints {
		if ep.HostID != endpoint.HostID || ep.ConnectionMode != endpoint.ConnectionMode {
			newEndpoints = append(newEndpoints, ep)
		}
	}
	newEndpoints = append(newEndpoints, *te)
	tunnel.Endpoints = newEndpoints

	return te, err
}

// Deletes endpoints on a tunnel.
// Returns error if the delete fails.
func (m *Manager) DeleteTunnelEndpoints(
	ctx context.Context, tunnel *Tunnel, Id string, options *TunnelRequestOptions,
) error {
	if Id == "" {
		return fmt.Errorf("Id must be provided and must not be nil")
	}
	path := fmt.Sprintf("%s/%s", endpointsApiSubPath, Id)

	url, err := m.buildTunnelSpecificUri(tunnel, path, options, "", false)
	if err != nil {
		return fmt.Errorf("error creating tunnel url: %w", err)
	}

	_, err = m.sendTunnelRequest(ctx, tunnel, options, http.MethodDelete, url, nil, nil, hostAccessTokenScope, true)
	if err != nil {
		return fmt.Errorf("error sending delete tunnel endpoint request: %w", err)
	}

	var newEndpoints []TunnelEndpoint
	for _, ep := range tunnel.Endpoints {
		if ep.ID != Id {
			newEndpoints = append(newEndpoints, ep)
		}
	}
	tunnel.Endpoints = newEndpoints

	return err
}

// Lists ports on the tunnel.
func (m *Manager) ListTunnelPorts(
	ctx context.Context, tunnel *Tunnel, options *TunnelRequestOptions,
) (tp []*TunnelPort, err error) {
	url, err := m.buildTunnelSpecificUri(tunnel, portsApiSubPath, options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodGet, url, nil, nil, readAccessTokenScopes, false)
	if err != nil {
		return nil, fmt.Errorf("error sending list tunnel ports request: %w", err)
	}

	var tunnelPortsResponse *TunnelPortListResponse
	// Read response into a tunnel port
	err = json.Unmarshal(response, &tunnelPortsResponse)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel ports: %w", err)
	}

	for i := range tunnelPortsResponse.Value {
		tp = append(tp, &tunnelPortsResponse.Value[i])
	}

	return tp, nil
}

func (m *Manager) GetTunnelPort(
	ctx context.Context, tunnel *Tunnel, port int, options *TunnelRequestOptions,
) (tp *TunnelPort, err error) {
	url, err := m.buildTunnelSpecificUri(tunnel, fmt.Sprintf("%s/%d", portsApiSubPath, port), options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodGet, url, nil, nil, readAccessTokenScopes, true)
	if err != nil {
		return nil, fmt.Errorf("error sending get tunnel port request: %w", err)
	}

	// Read response into a tunnel port
	err = json.Unmarshal(response, &tp)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel ports: %w", err)
	}
	return tp, nil
}

// Creates a port on the tunnel.
// Returns the created port or error if create fails.
func (m *Manager) CreateTunnelPort(
	ctx context.Context, tunnel *Tunnel, port *TunnelPort, options *TunnelRequestOptions,
) (tp *TunnelPort, err error) {
	options = withPreconditionHeader(options, "If-None-Match", "*", false)

	path := fmt.Sprintf("%s/%d", portsApiSubPath, port.PortNumber)
	url, err := m.buildTunnelSpecificUri(tunnel, path, options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	convertedPort, err := port.requestObject(tunnel)
	if err != nil {
		return nil, fmt.Errorf("error converting port for request: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, convertedPort, nil, managePortsAccessTokenScopes, true)
	if err != nil {
		return nil, fmt.Errorf("error sending create tunnel port request: %w", err)
	}

	// Read response into a tunnel port
	err = json.Unmarshal(response, &tp)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel port: %w", err)
	}

	// Updated local tunnel ports
	var newPorts []TunnelPort
	for _, p := range tunnel.Ports {
		if p.PortNumber != tp.PortNumber {
			newPorts = append(newPorts, p)
		}
	}
	newPorts = append(newPorts, *tp)
	tunnel.Ports = newPorts

	return tp, nil
}

// Updates a tunnel port.
// Returns the updated port or an error if the update fails.
func (m *Manager) UpdateTunnelPort(
	ctx context.Context, tunnel *Tunnel, port *TunnelPort, updateFields []string, options *TunnelRequestOptions,
) (tp *TunnelPort, err error) {
	if port.ClusterID != "" && tunnel.ClusterID != "" && port.ClusterID != tunnel.ClusterID {
		return nil, fmt.Errorf("cluster ids do not match")
	}

	options = withPreconditionHeader(options, "If-Match", "*", true)

	path := fmt.Sprintf("%s/%d", portsApiSubPath, port.PortNumber)
	url, err := m.buildTunnelSpecificUri(tunnel, path, options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	convertedPort, err := port.requestObject(tunnel)
	if err != nil {
		return nil, fmt.Errorf("error converting port for request: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, convertedPort, updateFields, managePortsAccessTokenScopes, true)
	if err != nil {
		return nil, fmt.Errorf("error sending update tunnel port request: %w", err)
	}

	// Read response into a tunnel port
	err = json.Unmarshal(response, &tp)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel port: %w", err)
	}

	// Updated local tunnel ports
	var newPorts []TunnelPort
	for _, p := range tunnel.Ports {
		if p.PortNumber != tp.PortNumber {
			newPorts = append(newPorts, p)
		}
	}
	newPorts = append(newPorts, *tp)
	tunnel.Ports = newPorts

	return tp, nil
}

// Updates a tunnel port or creates it if it does not exist.
// Returns the updated port or an error if the update fails.
func (m *Manager) CreateOrUpdateTunnelPort(
	ctx context.Context, tunnel *Tunnel, port *TunnelPort, options *TunnelRequestOptions,
) (tp *TunnelPort, err error) {
	path := fmt.Sprintf("%s/%d", portsApiSubPath, port.PortNumber)
	url, err := m.buildTunnelSpecificUri(tunnel, path, options, "", false)
	if err != nil {
		return nil, fmt.Errorf("error creating tunnel url: %w", err)
	}

	convertedPort, err := port.requestObject(tunnel)
	if err != nil {
		return nil, fmt.Errorf("error converting port for request: %w", err)
	}

	response, err := m.sendTunnelRequest(ctx, tunnel, options, http.MethodPut, url, convertedPort, nil, managePortsAccessTokenScopes, true)
	if err != nil {
		return nil, fmt.Errorf("error sending create tunnel port request: %w", err)
	}

	// Read response into a tunnel port
	err = json.Unmarshal(response, &tp)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to tunnel port: %w", err)
	}

	// Updated local tunnel ports
	var newPorts []TunnelPort
	for _, p := range tunnel.Ports {
		if p.PortNumber != tp.PortNumber {
			newPorts = append(newPorts, p)
		}
	}
	newPorts = append(newPorts, *tp)
	tunnel.Ports = newPorts

	return tp, nil
}

// Deletes a tunnel port.
// Returns error if the delete fails.
func (m *Manager) DeleteTunnelPort(
	ctx context.Context, tunnel *Tunnel, port uint16, options *TunnelRequestOptions,
) error {

	path := fmt.Sprintf("%s/%d", portsApiSubPath, port)
	url, err := m.buildTunnelSpecificUri(tunnel, path, options, "", false)
	if err != nil {
		return fmt.Errorf("error creating tunnel url: %w", err)
	}

	_, err = m.sendTunnelRequest(ctx, tunnel, options, http.MethodDelete, url, nil, nil, managePortsAccessTokenScopes, true)
	if err != nil {
		return fmt.Errorf("error sending get tunnel request: %w", err)
	}

	// Updated local tunnel ports
	var newPorts []TunnelPort
	for _, p := range tunnel.Ports {
		if p.PortNumber != port {
			newPorts = append(newPorts, p)
		}
	}
	tunnel.Ports = newPorts
	return nil
}

// Lists user limits.
// Returns error if the list fails.
func (m *Manager) ListUserLimits(ctx context.Context) (limits []*NamedRateStatus, err error) {
	url, err := m.buildUri("", userLimitsApiPath, nil, "")
	if err != nil {
		return nil, fmt.Errorf("error creating user limits url: %w", err)
	}
	token := m.tokenProvider()
	response, err := m.sendRequest(ctx, http.MethodGet, url, nil, nil, token, false)

	if err != nil {
		return nil, fmt.Errorf("error getting user limits: %w", err)
	}

	err = json.Unmarshal(response, &limits)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to NamedRateStatus: %w", err)
	}

	return limits, nil
}

func (m *Manager) ListClusters(ctx context.Context) (clusters []*ClusterDetails, err error) {
	url, err := m.buildUri("", clustersApiPath, nil, "")
	if err != nil {
		return nil, fmt.Errorf("error creating clusters url: %w", err)
	}
	response, err := m.sendRequest(ctx, http.MethodGet, url, nil, nil, "", false)

	if err != nil {
		return nil, fmt.Errorf("error getting list of clusters: %w", err)
	}

	err = json.Unmarshal(response, &clusters)
	if err != nil {
		return nil, fmt.Errorf("error parsing response json to ClusterDetails: %w", err)
	}

	return clusters, nil
}

// Gets cluster recommendations for tunnel creation based on capacity and availability.
// preferredClusterId and requiredGeo are optional; pass an empty string to omit them.
func (m *Manager) GetClusterRecommendations(
	ctx context.Context, preferredClusterId string, requiredGeo string,
) (recommendations *ClusterRecommendationResponse, err error) {
	recommendations, _, err = m.getClusterRecommendations(ctx, preferredClusterId, requiredGeo)
	return recommendations, err
}

// getClusterRecommendations requests cluster recommendations, reporting whether the
// caller's token was rejected.
//
// The token is sent so the service can identify the caller and apply its service tier.
// If the token is rejected the request is retried without it, because the service rejects
// a bad token before the controller runs and does not fall back to treating the caller as
// anonymous. Without the retry, one expired token would silently disable
// recommendation-based routing for that caller.
func (m *Manager) getClusterRecommendations(
	ctx context.Context, preferredClusterId string, requiredGeo string,
) (recommendations *ClusterRecommendationResponse, authRejected bool, err error) {
	queryValues := url.Values{}
	if preferredClusterId != "" {
		queryValues.Set("preferredClusterId", preferredClusterId)
	}
	if requiredGeo != "" {
		queryValues.Set("requiredGeo", requiredGeo)
	}

	path := clustersApiPath + recommendationsApiSubPath
	url, err := m.buildUri("", path, nil, queryValues.Encode())
	if err != nil {
		return nil, false, fmt.Errorf("error creating cluster recommendations url: %w", err)
	}

	token := m.tokenProvider()
	response, err := m.sendRequest(ctx, http.MethodGet, url, nil, nil, token, false)
	if err != nil && token != "" && isUnauthorized(err) {
		response, err = m.sendRequest(ctx, http.MethodGet, url, nil, nil, "", false)
		authRejected = err == nil
	}

	if err != nil {
		return nil, authRejected, fmt.Errorf("error getting cluster recommendations: %w", err)
	}

	err = json.Unmarshal(response, &recommendations)
	if err != nil {
		return nil, authRejected, fmt.Errorf("error parsing response json to ClusterRecommendationResponse: %w", err)
	}

	return recommendations, authRejected, nil
}

// isUnauthorized reports whether the error is a 401 or 403 from the service.
func isUnauthorized(err error) bool {
	var requestErr *requestError
	if !errors.As(err, &requestErr) {
		return false
	}
	return requestErr.statusCode == http.StatusUnauthorized ||
		requestErr.statusCode == http.StatusForbidden
}

// Checks if tunnel name is available
// Returns true if name is available
func (m *Manager) CheckNameAvailability(
	ctx context.Context, name string,
) (res bool, err error) {
	name = url.QueryEscape(name)
	path := fmt.Sprintf("%s/%s/%s", tunnelsApiPath, name, checkNameAvailabilityPath)
	url, err := m.buildUri("", path, nil, "")
	if err != nil {
		return false, fmt.Errorf("error creating check name availability url: %w", err)
	}
	response, err := m.sendRequest(ctx, http.MethodGet, url, nil, nil, "", false)
	if err != nil {
		return false, fmt.Errorf("error sending list tunnel request: %w", err)
	}

	err = json.Unmarshal(response, &res)
	if err != nil {
		return false, fmt.Errorf("error parsing response json to bool: %w", err)
	}

	return res, nil
}

func (m *Manager) sendTunnelRequest(
	ctx context.Context,
	tunnel *Tunnel,
	tunnelRequestOptions *TunnelRequestOptions,
	method string,
	uri *url.URL,
	requestObject interface{},
	partialFields []string,
	accessTokenScopes []TunnelAccessScope,
	allowNotFound bool,
	extraHeaders ...map[string]string,
) ([]byte, error) {
	authHeaderValue := m.getAccessToken(tunnel, tunnelRequestOptions, accessTokenScopes)
	requestHeaders := make([]map[string]string, 0, len(extraHeaders)+1)
	if tunnelRequestOptions != nil {
		requestHeaders = append(requestHeaders, tunnelRequestOptions.AdditionalHeaders)
	}
	requestHeaders = append(requestHeaders, extraHeaders...)
	return m.sendRequest(
		ctx, method, uri, requestObject, partialFields, authHeaderValue, allowNotFound, requestHeaders...)
}

// sendRequest sends a request to the service. requestHeaders are applied in order
// on top of manager-wide headers.
func (m *Manager) sendRequest(
	ctx context.Context,
	method string,
	uri *url.URL,
	requestObject interface{},
	partialFields []string,
	authHeaderValue string,
	allowNotFound bool,
	requestHeaders ...map[string]string,
) ([]byte, error) {
	request, err := m.createRequest(ctx, method, uri, requestObject, partialFields)
	if err != nil {
		return nil, fmt.Errorf("error creating request: %w", err)
	}

	// Add manager-level and per-request headers before SDK-owned headers so callers
	// cannot replace authentication or SDK identity values.
	setHeaders(request.Header, m.additionalHeaders)
	for _, headers := range requestHeaders {
		setHeaders(request.Header, headers)
	}

	if authHeaderValue != "" {
		request.Header.Set("Authorization", authHeaderValue)
	} else {
		request.Header.Del("Authorization")
	}

	userAgentString := ""
	for _, userAgent := range m.userAgents {
		if len(userAgent.Version) == 0 {
			userAgent.Version = "unknown"
		}
		if len(userAgent.Name) == 0 {
			return nil, fmt.Errorf("userAgent name cannot be empty")
		}
		userAgentString = fmt.Sprintf("%s%s/%s ", userAgentString, userAgent.Name, userAgent.Version)
	}
	userAgentString = strings.TrimSpace(userAgentString)
	request.Header.Set("User-Agent", fmt.Sprintf("%s %s", goUserAgent, userAgentString))
	request.Header.Set("Content-Type", "application/json;charset=UTF-8")

	result, err := m.httpClient.Do(request)
	if err != nil {
		return nil, fmt.Errorf("error sending request: %w", err)
	}

	defer result.Body.Close()

	// Handle non 200s responses
	if result.StatusCode > 300 {
		errorMessage, err := m.readProblemDetails(result)
		if err == nil && errorMessage != nil {
			return nil, &requestError{
				statusCode: result.StatusCode,
				message: fmt.Sprintf("unsuccessful request, response: %d %s\n\t%s",
					result.StatusCode, http.StatusText(result.StatusCode), *errorMessage),
			}
		} else {
			return nil, &requestError{
				statusCode: result.StatusCode,
				message: fmt.Sprintf("unsuccessful request, response: %d: %s\n\t%s",
					result.StatusCode, http.StatusText(result.StatusCode), err.Error()),
			}
		}
	}

	return io.ReadAll(result.Body)
}

func (m *Manager) createRequest(
	ctx context.Context,
	method string,
	uri *url.URL,
	requestObject interface{},
	partialFields []string,
) (*http.Request, error) {
	if requestObject == nil {
		return http.NewRequest(method, uri.String(), nil)
	}
	requestJson, err := partialMarshal(requestObject, partialFields)
	if err != nil {
		return nil, fmt.Errorf("error converting request object to json: %w", err)
	}
	return http.NewRequest(method, uri.String(), bytes.NewBuffer(requestJson))
}

func (m *Manager) readProblemDetails(response *http.Response) (*string, error) {
	errorBody, err := io.ReadAll(response.Body)
	if err != nil {
		return nil, fmt.Errorf("failed to read response body")
	}

	var problemDetails *ProblemDetails
	err = json.Unmarshal(errorBody, &problemDetails)
	if err != nil {
		return nil, fmt.Errorf("failed to unmarshal ProblemDetails")
	}

	if problemDetails.Title == "" && problemDetails.Detail == "" {
		return nil, fmt.Errorf("empty ProblemDetails")
	}

	var errorMessage string
	if problemDetails.Title != "" {
		errorMessage += problemDetails.Title
	}
	if problemDetails.Detail != "" {
		if len(errorMessage) > 0 {
			errorMessage += " "
		}
		errorMessage += problemDetails.Detail
	}
	for errorKey, errorDetail := range problemDetails.Errors {
		errorMessage += "\n\t" + errorKey + ": "
		for _, errorDetailMessage := range errorDetail {
			errorMessage += " "
			errorMessage += errorDetailMessage
		}
	}

	return &errorMessage, nil
}

func (m *Manager) getAccessToken(tunnel *Tunnel, tunnelRequestOptions *TunnelRequestOptions, accessTokenScopes []TunnelAccessScope) (token string) {
	if tunnelRequestOptions.AccessToken != "" {
		token = fmt.Sprintf("%s %s", tunnelAuthenticationScheme, tunnelRequestOptions.AccessToken)
	}
	if token == "" {
		token = m.tokenProvider()
	}
	if token == "" && tunnel != nil {
		for _, scope := range accessTokenScopes {
			var accessToken string
		tokensLoop:
			for tokenScope, token := range tunnel.AccessTokens {
				// Each key may be either a single scope or space-delimited list of scopes.
				var scopes = strings.Split(string(tokenScope), " ")
				for _, s := range scopes {
					if s == string(scope) {
						accessToken = token
						break tokensLoop
					}
				}
			}

			if accessToken != "" {
				token = fmt.Sprintf("%s %s", tunnelAuthenticationScheme, accessToken)
				break
			}
		}
	}
	return token
}

func validateClusterIdForHost(clusterId string, baseHostname string) error {
	normalized := strings.ToLower(clusterId)
	if TunnelConstraintsClusterIDRegex.MatchString(normalized) {
		return nil
	}
	if baseHostname == "localhost" || baseHostname == "tunnels.local.api.visualstudio.com" {
		if normalized == "localhost" || (len(normalized) == len("localhost")+1 &&
			strings.HasPrefix(normalized, "localhost") &&
			normalized[len(normalized)-1] >= '1' && normalized[len(normalized)-1] <= '9') {
			return nil
		}
	}
	return fmt.Errorf("invalid tunnel cluster ID: %q", clusterId)
}

func (m *Manager) buildUri(clusterId string, path string, options *TunnelRequestOptions, query string) (*url.URL, error) {
	// Copy the URL by value so that mutations below (Host, Path, RawQuery) do
	// not corrupt the shared manager URI (m.uri is a pointer).
	baseAddressValue := *m.uri
	baseAddress := &baseAddressValue
	if clusterId != "" && !m.isCustomDomain {
		if err := validateClusterIdForHost(clusterId, baseAddress.Hostname()); err != nil {
			return nil, err
		}
		// tunnels.local.api.visualstudio.com resolves to localhost (for local development).
		hostname := baseAddress.Hostname()
		if hostname != "localhost" &&
			hostname != "tunnels.local.api.visualstudio.com" &&
			!strings.HasPrefix(baseAddress.Host, clusterId+".") {
			// A specific cluster ID was specified (while not running on localhost).
			// Prepend the cluster ID to the hostname, and optionally strip a global prefix.
			baseAddress.Host = fmt.Sprintf("%s.%s", clusterId, baseAddress.Host)
			baseAddress.Host = strings.Replace(baseAddress.Host, "global.", "", 1)
		}
	}
	if options != nil {
		optionsQuery := options.queryString()
		if optionsQuery != "" {
			if query != "" {
				query = fmt.Sprintf("%s&%s", query, optionsQuery)
			} else {
				query = optionsQuery
			}
		}
	}

	if query != "" {
		query = fmt.Sprintf("%s&api-version=%s", query, m.apiVersion)
	} else {
		query = fmt.Sprintf("api-version=%s", m.apiVersion)
	}
	baseAddress.Path = path
	baseAddress.RawQuery = query
	return baseAddress, nil
}

func (m *Manager) buildTunnelSpecificUri(tunnel *Tunnel, path string, options *TunnelRequestOptions, query string, isCreate bool) (*url.URL, error) {
	var tunnelPath string
	if tunnel == nil {
		return nil, fmt.Errorf("tunnel cannot be nil to make uri")
	}
	switch {
	case (tunnel.ClusterID != "" || isCreate) && tunnel.TunnelID != "":
		tunnelPath = fmt.Sprintf("%s/%s", tunnelsApiPath, tunnel.TunnelID)
	case tunnel.Name != "":
		tunnelPath = fmt.Sprintf("%s/%s", tunnelsApiPath, tunnel.Name)
		if tunnel.Domain != "" {
			tunnelPath = fmt.Sprintf("%s/%s.%s", tunnelsApiPath, tunnel.Name, tunnel.Domain)
		}
	default:
		return nil, fmt.Errorf("tunnel must have either a name or cluster id and tunnel id")
	}
	return m.buildUri(tunnel.ClusterID, tunnelPath+path, options, query)
}

// The omitempty JSON tags on string fields make it impossible to intentionally supply
// empty string values when updating. As a workaround, this method marshals a given
// list of fields regardless of whether they are empty.
func partialMarshal(value interface{}, fields []string) ([]byte, error) {
	if len(fields) == 0 {
		return json.Marshal(value)
	}

	reflectValue := reflect.Indirect(reflect.ValueOf(value))
	reflectType := reflectValue.Type()

	m := map[string]interface{}{}

	for _, name := range fields {
		field, found := reflectType.FieldByName(name)
		if !found {
			return nil, fmt.Errorf("field '%s' not found in type '%s'", name, reflectType.Name())
		}

		jsonKey := strings.Split(field.Tag.Get("json"), ",")[0]
		value := reflectValue.FieldByIndex(field.Index).Interface()
		m[jsonKey] = value
	}

	return json.Marshal(m)
}

func contains(s []string, e string) bool {
	for _, a := range s {
		if a == e {
			return true
		}
	}
	return false
}
