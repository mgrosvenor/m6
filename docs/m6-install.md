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
| How the users are made | `sysusers.d`, applied by `systemd-sysusers` from the postinst |
| How the directories are made | `tmpfiles.d`, applied by `systemd-tmpfiles --create` from the postinst |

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
The per-service state directories (`/var/lib/m6-auth`, `/var/lib/m6-monitor`, `/var/lib/m6-redirect`) are created by the units' own `StateDirectory=` lines when the unit starts, not by the package.
The m6-http unit keeps no state and declares none.

## 4. Installing

Install m6 and the package that depends on it in one `dpkg -i`, so the dependency holds across the whole transaction:

```sh
sudo dpkg -i m6_1.21.0_amd64.deb site_1.0_amd64.deb
```

A node that runs m6 with no site installs m6 on its own:

```sh
sudo dpkg -i m6_1.21.0_amd64.deb
```

The postinst applies the `m6` group, the per-service users and the `/etc/m6` and `/run/m6` directories from the package's `sysusers.d` and `tmpfiles.d` files with `systemd-sysusers` and `systemd-tmpfiles --create`, so an install in a container or chroot with no systemd running gets them too.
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

A newer release is a newer `.deb` with a higher version.
Upgrade with one `dpkg -i` that installs the new m6 and the new site package together:

```sh
sudo dpkg -i m6_1.22.0_amd64.deb site_1.1_amd64.deb
```

dpkg replaces the binaries and the unit files, and the postinst restarts the running template instances with `deb-systemd-invoke try-restart`, so they run the new build.
Instances that were stopped stay stopped.
A downgrade is the same command with the previous pair, and the postinst restarts the instances the same way.

The build identity is in every binary: `m6-http --version-full` prints the full version with the commit, so a node can be asked which build it runs.

## 7. Removing and rolling back

Remove the package with:

```sh
sudo dpkg -r m6
```

The prerm stops the running template instances before the binaries go, and dpkg removes the binaries, units and examples.
The `m6` group, the service users and the `/etc/m6`, `/run/m6` and `/var/lib/m6-*` directories stay, because more than one package and the operator's config use them, and removing a shared system user when one package goes would break the rest.

Rolling back a release is reinstalling the previous pair of packages in one `dpkg -i`, never m6 alone.
Installing an older m6 on its own makes dpkg remove the site package that depends on the newer m6, so the rollback command names both:

```sh
sudo dpkg -i m6_1.21.0_amd64.deb site_1.0_amd64.deb
```

The previous binaries and units come back and the running instances are restarted, so a rollback needs no rebuild and takes seconds.
The packaging plan gives the full install and rollback sequence, including the database snapshots a migration adds.
