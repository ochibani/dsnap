Name:           distro-snapper-profiles
Version:        0.1.0
Release:        1%{?dist}
Summary:        Desktop environment and base profiles for distro-snapper

License:        AGPL-3.0-only
URL:            https://github.com/ochibani/dsnap
Source0:        %{name}-%{version}.tar.gz
BuildArch:      noarch

%description
Bundled dsnap profiles for Arch, Debian and Fedora desktop environments
and a no-desktop base system.

%prep
%autosetup -n %{name}-%{version}

%build

%install
install -d -m755 %{buildroot}%{_datadir}/dsnap/profiles
cp -a profiles/. %{buildroot}%{_datadir}/dsnap/profiles/
chmod -R u=rwX,go=rX %{buildroot}%{_datadir}/dsnap/profiles

%files
%license LICENSE
%{_datadir}/dsnap/profiles

%changelog
* Sun Nov 15 2026 Chibani <11yzyv86j@relay.firefox.com> - 0.1.0-1
- Initial package
