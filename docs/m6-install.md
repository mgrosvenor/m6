# Installing m6 from a Debian package

This page describes the `m6` Debian package: what it installs, how to install it, how to start a site with it, and how to upgrade it.
It is the packaging part of m6, first built in 1.21.

## Contents

1. [What the package is](#1-what-the-package-is)
2. [One package, not eight](#2-one-package-not-eight)
3. [What it installs](#3-what-it-installs)
4. [Installing](#4-installing)
5. [Configuring and starting a site](#5-configuring-and-starting-a-site)
6. [Upgrading](#6-upgrading)
7. [Removing and rolling back](#7-removing-and-rolling-back)

## 1. What the package is

The `m6` package is one `.deb` that holds all eight m6 applications, built once per release in m6's CI and attached to the GitHub release.
The eight applications are the six serving daemons (m6-http, m6-file, m6-html, m6-redirect, m6-auth-server, m6-monitor) and the two command-line tools (m6-md, m6-auth-cli).

The package carries no site, no domain, no host, no node name, no key, no certificate and no secret.
It is the generic platform.
The site, its rendered files, its config and its secrets belong to the site's own package or to the operator, as the packaging plan describes.

## 2. One package, not eight

The package ships one `.deb` rather than one per application, and the reason is simplicity.
One package means one version to pin, one dependency for a site's package to declare, and one group, one set of per-service users and one set of directories declared once instead of eight times.
A node installs `m6` and gets every tool, and the cost of the binaries a given node does not run is tens of megabytes of disk, which is small beside the operational cost of eight packages that each own a slice of one shared group and directory.

Table 1 gives the four things that decide the shape.

| question | answer |
|---|---|
| How many packages | one, `m6` |
| Which binaries | all eight applications |
| How the users are made | `sysusers.d` on a systemd host, the postinst everywhere |
| How the directories are made | `tmpfiles.d` on a systemd host, the postinst everywhere |

**Table 1: the package's shape.**

## 3. What it installs

Table 2 lists every path the package installs.

| path | what it holds | owner |
|---|---|---|
| `/usr/bin/m6-http`, `m6-file`, `m6-html`, `m6-redirect`, `m6-auth-server`, `m6-monitor`, `m6-md`, `m6-auth-cli` | the eight applications | root |
| `/usr/lib/systemd/system/m6-http@.service` and the five sibling `m6-*@.service` units | one template unit per daemon | root |
| `/usr/lib/sysusers.d/m6.conf` | the `m6` group and the per-service user declarations | root |
| `/usr/lib/tmpfiles.d/m6.conf` | the `/etc/m6` and `/run/m6` directory declarations | root |
| `/usr/share/m6/examples/` | example `site.toml` and one config per application | root |

**Table 2: every path the package installs.**

The template units are installed but never enabled or started, because a unit names the site directory and config the operator writes first.
Each service user has no home and no login shell, exactly as the user guide creates it.
`/run/m6` is 0770 owned by `root` with group `m6`, so every service user can bind its socket there while unrelated users cannot.
The per-service state directories (`/var/lib/m6-auth`, `/var/lib/m6-http`, `/var/lib/m6-monitor`, `/var/lib/m6-redirect`) are created by the units' own `StateDirectory=` lines when the unit starts, not by the package.

## 4. Installing

Install the built `.deb` directly:

```sh
sudo apt install ./m6_1.21.0_amd64.deb
```

The postinst creates the `m6` group, the per-service users and the `/etc/m6` and `/run/m6` directories, so an install in a container or chroot with no systemd running gets them too.
Confirm the install:

```sh
m6-http --version
ls -ld /etc/m6 /run/m6
getent passwd m6-http m6-file m6-html m6-redirect m6-auth-server m6-monitor
ls /usr/lib/systemd/system/m6-*.service
```

`m6-http --version` prints the tag the package was built from, and `--version-full` prints one line per m6 crate the binary links.

## 5. Configuring and starting a site

The package assumes one layout, and it is the same layout the site-layout document names.

| path | what lives there |
|---|---|
| `/srv/m6/<site>/` | the site directory: `site.toml` at the top, `apps/html/`, `apps/file/` and the rest |
| `/etc/m6/<site>/` | the per-site configs and the keys, outside the package |

**Table 3: the layout the template units assume.**

The template units take the site name as the instance, so `%i` is the site name.
Copy an example config, write the site, then enable and start the units:

```sh
sudo mkdir -p /etc/m6/example
sudo cp /usr/share/m6/examples/m6-http.toml /etc/m6/example/
# ... copy and edit the other configs, and place the site at /srv/m6/example ...

sudo systemctl enable --now m6-html@example m6-file@example m6-http@example
```

A deployment that keeps its sites somewhere other than `/srv/m6` writes its own units or drops override files into `/etc/systemd/system/`, and the package's units remain the reference shape.

## 6. Upgrading

A newer release is a newer `.deb` with a higher version:

```sh
sudo apt install ./m6_1.22.0_amd64.deb
```

dpkg replaces the binaries and the unit files, the postinst re-runs and is a no-op for the users and directories that already exist, and the running units keep running the old binaries until they are restarted.
Restart them to run the new build:

```sh
sudo systemctl restart 'm6-*@example'
```

The build identity is in every binary: `m6-http --version-full` prints the full version with the commit, so a node can be asked which build it runs.

## 7. Removing and rolling back

Remove the package with:

```sh
sudo apt remove m6
```

dpkg removes the binaries, units and examples.
The `m6` group, the service users and the `/etc/m6`, `/run/m6` and `/var/lib/m6-*` directories stay, because more than one package and the operator's config use them, and removing a shared system user when one package goes would break the rest.

Rolling back a release is reinstalling the previous `.deb`:

```sh
sudo apt install --allow-downgrades ./m6_1.21.0_amd64.deb
```

The previous binaries and units come back and the units are restarted, so a rollback needs no rebuild and takes seconds.
The packaging plan gives the full install and rollback sequence, including the database snapshots a migration adds.
