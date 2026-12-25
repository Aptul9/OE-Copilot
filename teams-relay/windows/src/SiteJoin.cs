using System;
using System.Collections.Generic;
using System.Net;
using System.Net.Http;
using System.Net.Http.Headers;
using System.Text.RegularExpressions;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;

namespace TeamsRelayWindows
{
    // The two lines the site shows under "Add from another computer" (app/src/components/RelayToken.tsx), as a person pastes
    // them: in any order, on one line or two, with spaces or quotes around. The token is never part of a message.
    public sealed class JoinLines
    {
        public string Url { get; private set; }
        public string Token { get; private set; }
        // what is wrong with the lines, for the person who pasted them; "" when they can be used
        public string Problem { get; private set; }

        const string Copy = " On the site press Copy again and paste both lines here.";

        static string Value(string text, string key)
        {
            Match found = Regex.Match(text, @"(?<![A-Z_])" + key + @"\s*[=:]\s*[""'`\u2018-\u201F]*\s*([^\s,;""'`\u2018-\u201F]+)", RegexOptions.IgnoreCase);
            return found.Success ? found.Groups[1].Value : "";
        }

        public static JoinLines Parse(string text)
        {
            // characters a chat or a web page leaves in copied text without showing them
            text = Regex.Replace(text ?? "", @"[\u200B-\u200D\u2060\uFEFF]", "");
            var lines = new JoinLines { Url = Value(text, "SERVER_URL").TrimEnd('/'), Token = Value(text, "SERVER_TOKEN"), Problem = "" };
            if (lines.Url.Length == 0 && lines.Token.Length == 0) lines.Problem = "These are not the lines of the site." + Copy;
            else if (lines.Token.Length == 0) lines.Problem = "The line SERVER_TOKEN is missing." + Copy;
            else if (lines.Url.Length == 0) lines.Problem = "The line SERVER_URL is missing." + Copy;
            // 32 is the least the relay takes (SERVER_TOKEN in app/src/local/config.ts)
            else if (!Regex.IsMatch(lines.Token, @"^[A-Za-z0-9._~+/=-]{32,512}\z")) lines.Problem = "The token is cut or damaged." + Copy;
            else
            {
                Uri uri;
                if (!Uri.TryCreate(lines.Url, UriKind.Absolute, out uri) || uri.Scheme != Uri.UriSchemeHttps && uri.Scheme != Uri.UriSchemeHttp || uri.UserInfo.Length > 0 || uri.Query.Length > 0 || uri.Fragment.Length > 0) lines.Problem = "The address of the site is damaged." + Copy;
                else if (uri.Scheme == Uri.UriSchemeHttp && !uri.IsLoopback) lines.Problem = "The address of the site must start with https://, or the token could be read on the way.";
            }
            return lines;
        }

        public string Host { get { return new Uri(Url).Host; } }
    }

    // Asks the site who the token belongs to, before anything is written here. GET /api/relay/browser only looks the account
    // up (app/webapp-rs/src/routes/relay.rs): nothing changes on the site.
    public static class SiteCheck
    {
        const string Again = " Try again in a few minutes.";

        public static HttpClient Client()
        {
            // no redirects: the token goes to the address pasted and nowhere else
            return new HttpClient(new HttpClientHandler { DefaultProxyCredentials = CredentialCache.DefaultCredentials, AllowAutoRedirect = false, UseCookies = false }) { Timeout = TimeSpan.FromSeconds(20) };
        }

        // "" when the site knows the token, otherwise what is wrong and what to do about it
        public static async Task<string> Run(HttpClient http, JoinLines lines, CancellationToken cancel)
        {
            string host = lines.Host;
            try
            {
                using (var request = new HttpRequestMessage(HttpMethod.Get, lines.Url + "/api/relay/browser"))
                {
                    request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", lines.Token);
                    using (HttpResponseMessage response = await http.SendAsync(request, cancel))
                        return Answer(host, (int)response.StatusCode, await response.Content.ReadAsStringAsync());
                }
            }
            catch (OperationCanceledException)
            {
                cancel.ThrowIfCancellationRequested();
                return host + " does not answer. Check the internet connection of this PC." + Again;
            }
            catch (HttpRequestException exception) { return Unreachable(host, exception.InnerException as WebException); }
        }

        public static string Answer(string host, int status, string body)
        {
            if (status == 200 && IsAccount(body)) return "";
            if (status == 401) return "The site does not know this token: it was replaced or its account was removed. On the site open Settings, then the relay tokens of the Teams accounts, press New token and paste the new lines here.";
            if (status == 407) return "The network of this PC asks for a sign-in of its own before it lets TeamsRelay out. Ask whoever runs the network to allow " + host + ".";
            if (status >= 500) return host + " has a problem of its own (HTTP " + status + ")." + Again;
            if (status == 429) return host + " gets too many requests from here." + Again;
            return "Something else answers at " + host + " (HTTP " + status + "), not the site of TeamsRelay. Check that the address in the first line is the one you open in the browser. On a company network, a page of the network may stand in between.";
        }

        static bool IsAccount(string body)
        {
            try
            {
                var values = new JavaScriptSerializer().DeserializeObject(body ?? "") as Dictionary<string, object>;
                object slot;
                return values != null && values.TryGetValue("slot", out slot) && slot is int;
            }
            catch (ArgumentException) { return false; }
            catch (InvalidOperationException) { return false; }
        }

        static string Unreachable(string host, WebException reason)
        {
            switch (reason == null ? WebExceptionStatus.UnknownError : reason.Status)
            {
                case WebExceptionStatus.NameResolutionFailure: return host + " was not found. Check the internet connection of this PC, then the address in the first line.";
                case WebExceptionStatus.TrustFailure:
                case WebExceptionStatus.SecureChannelFailure: return "Windows does not trust the secure connection to " + host + ". Check date and time of this PC. On a company network, ask whoever runs it to allow " + host + ".";
                case WebExceptionStatus.ProxyNameResolutionFailure:
                case WebExceptionStatus.RequestProhibitedByProxy: return "The proxy of this network does not let TeamsRelay reach " + host + ". Ask whoever runs the network to allow it.";
                default: return host + " cannot be reached. Check the internet connection of this PC and the address in the first line." + Again;
            }
        }
    }
}
