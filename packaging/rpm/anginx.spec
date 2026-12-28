# anginx RPM spec（最小形态；rpmbuild 路线——脚本见
# scripts/package-rpm.sh）。布局对照 install.sh 的 prefix 约定。
Name:           anginx
Version:        @VERSION@
Release:        1%{?dist}
Summary:        Rust + io_uring reimplementation of nginx
License:        MIT
Url:            https://github.com/huism/anginx

%description
anginx replicates nginx functionality on an io_uring-based async
event loop (Linux only). Static file serving, reverse proxy, HTTP/2,
TLS, gzip, and the full directive set of the reference configuration
are supported.

%prep
# 源码由脚本预置（无上游 tarball——构建产物直装）

%build
# 预构建（cargo build --release -p ngx-main）

%install
mkdir -p %{buildroot}%{_bindir} %{_sysconfdir}/anginx %{_localstatedir}/log/anginx %{_unitdir}
install -m 755 %{_sourcedir}/anginx %{buildroot}%{_bindir}/anginx
install -m 644 %{_sourcedir}/nginx.conf %{buildroot}%{_sysconfdir}/anginx/nginx.conf
install -m 644 %{_sourcedir}/anginx.service %{buildroot}%{_unitdir}/anginx.service

%files
%{_bindir}/anginx
%config(noreplace) %{_sysconfdir}/anginx/nginx.conf
%{_unitdir}/anginx.service
%dir %{_localstatedir}/log/anginx

%post
%systemd_post anginx.service

%preun
%systemd_preun anginx.service

%postun
%systemd_postun_with_restart anginx.service

%changelog