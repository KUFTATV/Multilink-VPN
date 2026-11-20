#!/usr/bin/env bash
# Creates or removes the "mlv-server" network namespace used for local testing.
set -e

case "$1" in
  up)
    #up creates a virtual isolated network between the host(this) and mlv-server
    #veth=virtual ethernet
    ip netns add mlv-server                               #create said namespace(mlv-server)
    ip link add veth-cli type veth peer name veth-srv     # virtual cable client side to server
    ip link set veth-srv netns mlv-server                 # move one end into the namespace
    ip addr add 10.99.0.1/24 dev veth-cli                 #assignning IPV4 10.99.0.1 with a cidr 24 to host veth-cli.
    ip link set veth-cli up
    ip netns exec mlv-server ip addr add 10.99.0.2/24 dev veth-srv   #runs the ip assignning inside of the name server mlv-server and assigns veth-serv the ip 10.99.0.2
    ip netns exec mlv-server ip link set veth-srv up #runs veth-srv up inside mlv-server
    ip netns exec mlv-server ip link set lo up  #brings localHost(loopback) up inside of the server
    echo "namespace mlv-server ready (server address 10.99.0.2)"
    ;;
  down)
    ip netns del mlv-server     # also deletes the veth cable
    echo "namespace mlv-server removed"
    ;;
  *)
    echo "usage: sudo $0 up|down"
    exit 1
    ;;
esac
