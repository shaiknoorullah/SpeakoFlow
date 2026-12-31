# Linux build with the Claude Code relay

Unofficial build of this fork, version 2.2.0, x86_64, from commit 32c403c on `claude-relay`.
Needs glibc 2.39 or newer (Ubuntu 24.04+, Debian 13+).

```bash
curl -LO https://github.com/shaiknoorullah/SpeakoFlow/raw/linux-builds/SpeakoFlow_2.2.0_amd64.deb
sudo apt install ./SpeakoFlow_2.2.0_amd64.deb
```

Then turn on **Assistant** and **Enable Claude Code**, and follow
[the guide](https://github.com/shaiknoorullah/SpeakoFlow/blob/claude-relay/docs-site/assistant/claude-code.mdx).

It does not take updates from the original project. Checked to start on a virtual
display without a GPU; not tested with a real desktop, microphone or Claude Code session.
