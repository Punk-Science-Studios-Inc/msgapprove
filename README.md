# msgapprove

Approve a draft message in a local browser before it goes out.

An agent writes a commit message, MR/PR description, comment or email. `msgapprove` opens it in a form. You approve it, edit and approve it, or reject it with a reason. The agent uses only the approved text.

## Build

```bash
cargo build --release
```

## Use

```bash
msgapprove --kind commit --context "repo main" --body-file draft.txt --out approved.txt
msgapprove --kind mr --context "repo feature -> main" --title-file title.txt --body-file body.txt --json
msgapprove --kind email --context "to: someone@example.com" --title-file subject.txt --body-file body.txt --json
```

`--kind` is `commit`, `mr`, `pr`, `comment` or `email`. MR, PR and email always show a title field (labelled "Subject" for email).

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Approved. The text is in `--out` or on stdout. |
| 1 | Rejected. The reason is on stdout. |
| 2 | Error. |
| 3 | Timed out (default `2h`). |

## Security

The form listens on `127.0.0.1` only, on a random port, behind a random 256-bit token in the URL. It checks `Host` and `Origin`, and sends a strict Content-Security-Policy.

## License

MIT. See [LICENSE](LICENSE).
