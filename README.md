# dlr

A command-line downloader, simpler than curl, written in 100% Rust.

`dlr URL` saves the file under its own name, follows redirects, retries after transient failures,
resumes interrupted downloads, shows its progress and fails on HTTP errors, without a single option.
It also downloads several files at once, fetches a large file over several connections,
and sends the requests of web APIs: headers, credentials, JSON, forms and uploads.

## Installation

```sh
cargo install --git https://github.com/corebreaker/dlr
```

From a clone, `cargo install --path .` does the same.
dlr needs Rust 1.89 or later. It compiles no C code: there is no OpenSSL to install.

## Downloading

```sh
dlr https://example.com/files/report.pdf            # saved as report.pdf
dlr example.com/files/report.pdf                    # https:// is assumed
dlr -o latest.pdf https://example.com/files/report.pdf
dlr -P downloads https://example.com/a.zip https://example.com/b.zip
dlr -i urls.txt -j 8                                # the URLs of a list, 8 files at once
dlr -n 4 https://example.com/images/disk.iso        # one file over 4 connections
dlr --sha256 "$DIGEST" https://example.com/tool.tar.gz
dlr -o - https://example.com/data.csv | wc -l       # to stdout
```

A list given with `-i` holds one URL per line, and `-i -` reads it from stdin;
blank lines and lines starting with `#` are skipped.

An interrupted download resumes where it stopped: run the same command again.
dlr keeps `report.pdf.part` and its control file `report.pdf.dlr` for that, after Ctrl+C too,
provided the server tells the version of the file with a strong ETag or a modification date.
Without one, or when that version changed, the download starts over.

## Sending requests

With data to send, or with another method than GET, dlr makes a single request
and prints the answer on stdout, unless `-o` or `-P` asks for a file.

```sh
dlr --json '{"name": "dlr"}' https://api.example.com/items     # POST, as JSON
dlr --json @order.json https://api.example.com/orders          # the JSON of a file
dlr -d name=dlr -d lang=rust https://example.com/form          # POST name=dlr&lang=rust, as a form
dlr -F title=Notes -F doc=@notes.txt https://example.com/upload  # POST a multipart form
dlr -T backup.tar https://example.com/backups/backup.tar       # PUT a file; -T - sends stdin
dlr -X DELETE https://api.example.com/items/42
dlr -H "Accept: application/json" -o - https://api.example.com/items
dlr -u alice https://example.com/private/report.pdf            # asks for the password
dlr --bearer "$TOKEN" -o - https://api.example.com/me
dlr -v https://example.com/files/report.pdf                    # requests and answer headers on stderr
```

- `-d` sends its values joined with `&`, as `application/x-www-form-urlencoded`;
  `--json` sets `Content-Type` and `Accept` to `application/json`. `-H` replaces any of these headers.
- `@FILE` and `@-` send a file or stdin as they are, line breaks included.
- A POST or a PATCH is only tried again when the server cannot have handled it:
  the request could not be sent, or the answer was 408, 429 or 503. A body read from stdin is never sent twice.
- Passwords and tokens never appear in what dlr prints, `-v` included, nor in its control files.
  They follow redirects to the same host only.
- An HTTP error quotes the start of a text answer, such as the error of an API:

```text
dlr: https://api.example.com/items: server answered HTTP 422 Unprocessable Entity: {"error": "name is missing"}
```

## Proxies and certificates

```sh
dlr -x proxy.example.com:3128 https://example.com/file.zip     # http:// is assumed
dlr -x socks5h://127.0.0.1:1080 https://example.com/file.zip
dlr --cacert company-ca.pem https://intranet.example.com/file.zip
dlr -k https://192.168.1.10/firmware.bin                       # certificate not checked
```

- `-x` takes http, https, socks4, socks4a, socks5 and socks5h proxies, with an optional `user:password@`.
- Without `-x`, the first of `ALL_PROXY`, `HTTPS_PROXY` and `HTTP_PROXY` that is set, in capitals or not,
  applies to every URL, http or https, except the hosts that `NO_PROXY` lists.
- HTTP proxies carry every request through a `CONNECT` tunnel, http URLs included:
  a proxy that only opens tunnels to port 443 refuses http URLs.
- `--cacert` replaces Mozilla's authorities, as with curl. `-k` checks nothing, and says so.

## How dlr behaves

- **Names.** A file is named after the `Content-Disposition` header, else after the last segment of its URL,
  after redirects, else `index.html`. The name is made safe: it cannot leave the target directory,
  start with a dot or be a name that Windows refuses.
- **Existing files** are never overwritten without `--force`.
- **Retries.** Network errors, timeouts and the answers 408, 429, 500, 502, 503 and 504 are retried 3 times
  (`--retries`), after 1 s (`--retry-delay`), then twice as long each time, up to 60 s; `Retry-After` wins.
  The count starts over whenever the download gets further than before.
- **Timeouts.** dlr gives up connecting after 30 s (`--connect-timeout`),
  and when the server stays silent for 60 s (`--read-timeout`).
- **Several connections.** With `-n`, a file larger than 2 MiB is fetched over up to N connections,
  when the server accepts range requests. A connection that runs out of work takes half of the largest remainder.
- **Checksum.** With `--sha256`, a download that does not match is deleted, and dlr fails.
- **Compression.** dlr does not ask for compressed transfers, and saves what the server sends byte for byte.
- **Output.** `-q` hides the progress bars and the notices; errors are still reported.
- **Exit codes.** 0 on success, 1 when a download or a request fails, 2 for a usage error, 130 after Ctrl+C.

## Coming from curl

| Task | curl | dlr |
|---|---|---|
| Save a file under its name, follow redirects, fail on errors | `curl -fLOJ URL` | `dlr URL` |
| Resume an interrupted download | `curl -fLO -C - URL` | `dlr URL`, run again |
| Retry after transient failures | `curl --retry 3 …` | by default |
| Download several files at once | `curl -fLZ --remote-name-all URL1 URL2` | `dlr URL1 URL2` |
| Send JSON | `curl -f --json @order.json URL` | `dlr --json @order.json URL` |
| Upload a file | `curl -fT backup.tar URL` | `dlr -T backup.tar URL` |

Differences worth knowing:

- `-d @FILE` sends the file unchanged, like `--data-binary` in curl, whose `-d @FILE` drops line breaks.
- `-X` accepts any case: `-X delete` sends `DELETE`.
- `HTTP_PROXY` also applies to https URLs, when neither `ALL_PROXY` nor `HTTPS_PROXY` is set.
- dlr speaks HTTP/1.1 only and keeps no cookies: send them with `-H "Cookie: …"`.

## Building and testing

```sh
cargo build --release
cargo test                                  # local tests only
cargo test --test network -- --ignored      # against public servers
```

`tests/pure_rust.rs` guards the main constraint: no crate of the compiled dependency graph builds or links C code.
TLS runs on rustls, with the RustCrypto provider and Mozilla's root certificates (webpki-roots).

## License

MIT: see [LICENSE](LICENSE).
