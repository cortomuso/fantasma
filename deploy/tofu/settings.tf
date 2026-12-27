terraform {
  required_version = ">= 1.13"

  required_providers {
    upcloud = {
      source  = "UpCloudLtd/upcloud"
      version = "5.51.1"
    }
  }

  backend "s3" {
    bucket       = var.bucket
    key          = "infrastructure/${var.env}.tfstate"
    region       = "fr-par"
    endpoints    = { s3 = "https://s3.fr-par.scw.cloud" }
    use_lockfile = true

    # Scaleway speaks S3 but has no other AWS service to ask.
    skip_credentials_validation = true
    skip_metadata_api_check     = true
    skip_region_validation      = true
    skip_requesting_account_id  = true
    skip_s3_checksum            = true
  }

  # The state holds the password of the database.
  encryption {
    key_provider "pbkdf2" "passphrase" {
      passphrase = var.passphrase
    }
    method "aes_gcm" "passphrase" {
      keys = key_provider.pbkdf2.passphrase
    }
    state {
      method   = method.aes_gcm.passphrase
      enforced = true
    }
    plan {
      method   = method.aes_gcm.passphrase
      enforced = true
    }
  }
}

variable "env" {
  type = string
  validation {
    condition     = contains(["prod", "staging"], var.env)
    error_message = "The environment is prod or staging."
  }
}

variable "hostname" {
  type        = string
  description = "The public name of the server, like app.example.com."
}

variable "ssh_key" {
  type        = string
  description = "The public SSH key that enters a new server as root."
}

variable "certificate" {
  type        = bool
  description = "Whether the public name already points to the load balancer. The certificate needs it."
}

variable "bucket" {
  type = string
}

variable "passphrase" {
  type      = string
  sensitive = true
}

locals {
  name = "fantasma-${var.env}"
  zone = "de-fra1"
  prod = var.env == "prod"
  # Two networks of one account must not overlap.
  network = local.prod ? "10.0.1.0/24" : "10.0.2.0/24"
}
