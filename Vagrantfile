# Vagrantfile — Arch Linux VM for running icedtea-wm as a real compositor
# process, on its own (virtual) display.
#
# Two providers, the same guest:
#
# - VirtualBox: the VMSVGA graphics controller, which the guest exposes as a
#   DRM/KMS device via the `vmwgfx` driver; the VirtualBox GUI window shows it.
# - libvirt (QEMU/KVM, e.g. on Linux or WSL2 with /dev/kvm): a virtio GPU,
#   which the guest drives with `virtio_gpu`; a SPICE viewer shows it
#   (`virt-viewer`, which a trigger below opens after `vagrant up`).
#
# Either way wlroots' DRM backend drives the virtual GPU directly, so the
# compositor's actual output is what the console window shows — no nested
# session involved.
#
# Usage:
#   vagrant up            # first boot: provisions + builds (takes a while)
#   vagrant up --provider=libvirt   # the same, on QEMU/KVM
#   ICEDTEA_VIEWER=0 vagrant up     # libvirt: do not open the viewer
#   vagrant rsync         # push local source changes into the VM
#   vagrant provision     # reinstall the session artifacts + rebuild
#   vagrant/verify.sh     # screenshot-assert the desktop is up
#
# Boot lands on the wdm greeter (user/password: vagrant/vagrant); logging in
# runs the repo's own icedtea session (`icedtea-session-start --wait` starts
# `icedtea-session.target`). There is no launcher to run by hand. Click into
# the window to give it keyboard/mouse; VirtualBox's Host key (Right Ctrl by
# default) or virt-viewer's Ctrl+Alt releases the grab.

# Under WSL, Vagrant's default provider is a Windows-side VirtualBox it
# refuses to reach without opt-in; WSL2 has /dev/kvm, so default to libvirt
# there instead (an explicit --provider or VAGRANT_DEFAULT_PROVIDER wins).
if File.readable?("/proc/version") && File.read("/proc/version") =~ /microsoft/i
  ENV["VAGRANT_DEFAULT_PROVIDER"] ||= "libvirt"
end

# The guest has no `.git` (rsync excludes it), so stamp the host revision here
# and hand it to the build provisioner for BUILD_INFO.
build_rev = `git -C "#{File.dirname(__FILE__)}" rev-parse --short HEAD 2>/dev/null`.strip
build_rev = "unknown" if build_rev.empty?

Vagrant.configure("2") do |config|
  # generic/arch, not archlinux/archlinux: the official box stopped shipping
  # a virtualbox provider (libvirt only). The generic box is an older Arch
  # snapshot; provisioning refreshes the keyring and full-upgrades it.
  config.vm.box = "generic/arch"
  config.vm.hostname = "icedtea-vm"

  # rsync (one-way, host -> guest). `session/`, the unit files and the
  # wallpaper asset ride this same tree: provisioning installs them from the
  # guest's copy, so the VM's session is always the checked-in one.
  config.vm.synced_folder ".", "/home/vagrant/icedtea-wm",
    type: "rsync",
    rsync__args: ["--archive", "--delete"],
    # The box is an old Arch snapshot, and Vagrant installs rsync into it with
    # a bare `pacman -Sy rsync`: a partial upgrade, so that rsync can need a
    # newer libcrypto than the box has and not start. Heal that on the guest
    # side before the first sync (provisioning, which full-upgrades, runs only
    # after it); a working rsync skips straight to it.
    rsync__rsync_path: %q{sudo sh -c 'rsync --version >/dev/null 2>&1 || { pacman -Sy --noconfirm archlinux-keyring && pacman -Su --noconfirm; } >&2; exec rsync "$@"' rsync},
    rsync__exclude: [".git/", "target/", ".remember/", ".superpowers/", ".claude/", ".vagrant/", ".worktrees/"]

  config.vm.provider "virtualbox" do |vb|
    vb.name = "icedtea-wm"
    vb.gui = true
    vb.memory = 4096
    vb.cpus = 4
    vb.customize ["modifyvm", :id, "--graphicscontroller", "vmsvga"]
    vb.customize ["modifyvm", :id, "--vram", "128"]
    vb.customize ["modifyvm", :id, "--accelerate-3d", "on"]
  end

  # The libvirt domain is `icedtea-wm` (prefix + the machine's name, which
  # stays `default` so an existing VirtualBox machine's state is untouched).
  # No 3D: the guest renders with pixman (see provision-system.sh), so the
  # virtio GPU needs no virgl, and the host needs no GPU passthrough.
  config.vm.provider "libvirt" do |lv, override|
    lv.default_prefix = "icedtea-wm-"
    lv.memory = 8192
    lv.cpus = 8
    lv.cpu_mode = "host-passthrough"
    lv.video_type = "virtio"
    # SPICE over libvirt's own channel (`virt-viewer --attach`): no TCP
    # port is opened.
    lv.graphics_type = "spice"
    # An absolute pointer: the viewer's cursor and the guest's agree without
    # a grab.
    lv.input type: "tablet", bus: "usb"
    lv.channel type: "spicevmc", target_name: "com.redhat.spice.0", target_type: "virtio"
    # vagrant-libvirt shares the project as /vagrant over NFS by default,
    # which needs a host NFS server; nothing here uses /vagrant (the tree is
    # rsynced to ~/icedtea-wm above).
    override.vm.synced_folder ".", "/vagrant", disabled: true

    # The VirtualBox GUI window opens by itself; a SPICE display needs a
    # viewer. Open one, detached, once the machine is up.
    override.trigger.after [:up, :reload, :resume] do |t|
      t.info = "Opening the VM's display (virt-viewer)"
      t.ruby do |_env, machine|
        next if ENV["ICEDTEA_VIEWER"] == "0"
        uri = machine.provider_config.uri
        domain = "icedtea-wm-default"
        if system("command -v virt-viewer >/dev/null 2>&1")
          pid = Process.spawn("virt-viewer", "--connect", uri, "--attach", "--wait", "--reconnect", domain,
                              in: :close, out: File::NULL, err: File::NULL, pgroup: true)
          Process.detach(pid)
        else
          machine.ui.warn("virt-viewer not found; open the display with: virt-viewer --connect #{uri} --attach #{domain}")
        end
      end
    end
  end

  # Root phase: packages, seatd, groups, session units/asset, wdm.
  config.vm.provision "system", type: "shell", path: "vagrant/provision-system.sh"

  # User phase: rust toolchain + release build, as the vagrant user. The host
  # revision rides the provisioner environment down to BUILD_INFO.
  config.vm.provision "build", type: "shell",
    path: "vagrant/provision-build.sh", privileged: false,
    env: { "ICEDTEA_BUILD_REV" => build_rev }
end
