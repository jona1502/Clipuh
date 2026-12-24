import { site } from "./site";

/**
 * The release offered on the site. Every file name must exist in that GitHub
 * release: after publishing a new one, change `version` and check the links.
 * Requirements describe THIS release, not the current source code.
 */
export const release = {
  version: "0.2.0-rc.2",
  label: "Beta 0.2.0-rc.2",
} as const;

const tag = `v${release.version}`;
const asset = (file: string) =>
  `${site.repositoryUrl}/releases/download/${tag}/${file}`;

export const releaseNotesUrl = `${site.repositoryUrl}/releases/tag/${tag}`;

export interface PlatformDownload {
  id: "windows" | "linux";
  name: string;
  /** Main button. */
  action: string;
  url: string;
  checksumUrl: string;
  /** Further files, e.g. the portable version. */
  extra?: { label: string; url: string };
  requirements: string[];
  /** How to install, and what to expect on first start. */
  install: string;
}

const linuxArchive = `clipuh-${tag}-linux-x86_64.tar.gz`;

export const downloads: PlatformDownload[] = [
  {
    id: "windows",
    name: "Windows",
    action: "Download for Windows",
    url: asset("clipuh-setup.exe"),
    checksumUrl: asset("clipuh-setup.exe.sha256"),
    extra: {
      label: "Portable ZIP",
      url: asset(`clipuh-${tag}-windows-x64.zip`),
    },
    requirements: [
      "Windows 10 or 11, 64-bit",
      "GPU with a hardware H.264 encoder (NVENC, AMF or Quick Sync)",
      "Audio from single apps needs Windows 11",
    ],
    install:
      "Run the setup, no administrator rights needed. The files are not code-signed yet, so SmartScreen may warn. Updates install from within the app.",
  },
  {
    id: "linux",
    name: "Linux",
    action: "Download for Linux",
    url: asset(linuxArchive),
    checksumUrl: asset(`${linuxArchive}.sha256`),
    requirements: [
      "x86_64, as recent as Ubuntu 24.04, Wayland or X11",
      "AMD or Intel GPU with VA-API H.264 encoding",
      "PipeWire, xdg-desktop-portal and GStreamer 1.24 or newer",
    ],
    install:
      "Unpack the archive and run ./install.sh. The README inside lists the packages for Ubuntu, Fedora and Arch. This version does not support NVIDIA cards on Linux yet.",
  },
];
