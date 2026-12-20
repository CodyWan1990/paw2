# Built by build.sh, which passes pkgver (same scheme as the Arch PKGBUILD).
# The 0 fallback only lets `dnf builddep` read this spec without it.
%global debug_package %{nil}

Name:           paw2
Version:        %{?pkgver}%{!?pkgver:0}
Release:        1%{?dist}
Summary:        Gaming-focused Wayland compositor
License:        MIT AND OFL-1.1
URL:            https://github.com/CodyWan1990/paw2
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  pkgconf-pkg-config
BuildRequires:  systemd-rpm-macros
BuildRequires:  libdisplay-info-devel
BuildRequires:  libglvnd-devel
BuildRequires:  libinput-devel
BuildRequires:  libseat-devel
BuildRequires:  libxkbcommon-devel
BuildRequires:  mesa-libgbm-devel
BuildRequires:  systemd-devel
BuildRequires:  wayland-devel

# Shared libraries are picked up automatically; these are the runtime pieces rpm can't see.
Requires:       gnome-keyring
Requires:       gnome-keyring-pam
Requires:       libsecret
Requires:       xdg-desktop-portal
Requires:       xdg-desktop-portal-gtk
Requires:       xdg-desktop-portal-wlr
Requires:       xorg-x11-server-Xwayland
Recommends:     grim
Recommends:     slurp
Suggests:       kitty

%description
Paw2 is a small Wayland compositor built for gaming.

%prep
%autosetup

%build
cargo build --release --locked

%check
cargo test --release --locked

%install
install -Dm755 target/release/paw2 %{buildroot}%{_bindir}/paw2
install -Dm644 packaging/paw2.desktop %{buildroot}%{_datadir}/wayland-sessions/paw2.desktop
install -Dm644 packaging/paw2-portals.conf %{buildroot}%{_datadir}/xdg-desktop-portal/paw2-portals.conf
install -Dm644 packaging/paw2-session.target %{buildroot}%{_userunitdir}/paw2-session.target

%files
%license LICENSE LICENSES/Smithay.txt LICENSES/NotoSans.txt THIRD_PARTY_LICENSES.html
%doc EXAMPLE.toml
%{_bindir}/paw2
%{_datadir}/wayland-sessions/paw2.desktop
%{_datadir}/xdg-desktop-portal/paw2-portals.conf
%{_userunitdir}/paw2-session.target
